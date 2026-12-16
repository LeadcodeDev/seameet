use std::io;
use std::path::{Path, PathBuf};

use bytes::Bytes;
use tokio::fs::{self, DirBuilder, File, OpenOptions};
use tokio::io::AsyncWriteExt;
use uuid::Uuid;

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

/// Writer that streams into `{dest}.{random}.partial` and renames on finish.
pub struct FsWriter {
    file: File,
    partial: PathBuf,
    dest: PathBuf,
    stop: PathBuf,
}

fn backend(e: io::Error) -> SinkError {
    SinkError::Backend(Box::new(e))
}

const PARTIAL_SUFFIX: &str = ".partial";

const FILE_MODE: u32 = 0o600;
const DIR_MODE: u32 = 0o700;

fn partial_path(dest: &Path) -> PathBuf {
    let mut name = dest.as_os_str().to_owned();
    name.push(".");
    name.push(Uuid::new_v4().simple().to_string());
    name.push(PARTIAL_SUFFIX);
    PathBuf::from(name)
}

async fn create_dirs(dir: &Path) -> io::Result<()> {
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    builder.mode(DIR_MODE);
    builder.create(dir).await
}

async fn create_private_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(FILE_MODE);
    options.open(path).await
}

async fn existing_ancestor(dir: &Path) -> Result<Option<PathBuf>, SinkError> {
    for candidate in dir.ancestors() {
        if fs::try_exists(candidate).await.map_err(backend)? {
            return Ok(Some(candidate.to_path_buf()));
        }
    }
    Ok(None)
}

fn sync_stop(root: &Path, existing: Option<PathBuf>) -> PathBuf {
    match existing {
        Some(base) if root.starts_with(&base) => base,
        _ => root.to_path_buf(),
    }
}

async fn open_partial(root: &Path, dest: &Path) -> Result<(File, PathBuf, PathBuf), SinkError> {
    let stop = match dest.parent() {
        Some(parent) => {
            let existing = existing_ancestor(parent).await?;
            create_dirs(parent).await.map_err(backend)?;
            sync_stop(root, existing)
        }
        None => root.to_path_buf(),
    };
    let partial = partial_path(dest);
    let file = create_private_file(&partial).await.map_err(backend)?;
    Ok((file, partial, stop))
}

async fn commit(mut file: File, partial: &Path, dest: &Path, stop: &Path) -> Result<(), SinkError> {
    file.flush().await.map_err(backend)?;
    file.sync_all().await.map_err(backend)?;
    drop(file);
    fs::rename(partial, dest).await.map_err(backend)?;
    for dir in dirs_to_sync(dest, stop) {
        sync_dir(dir).await?;
    }
    Ok(())
}

fn dirs_to_sync<'a>(dest: &'a Path, stop: &'a Path) -> impl Iterator<Item = &'a Path> {
    let mut done = false;
    dest.ancestors()
        .skip(1)
        .filter(|dir| !dir.as_os_str().is_empty())
        .take_while(move |dir| {
            if done {
                return false;
            }
            done = *dir == stop || !dir.starts_with(stop);
            true
        })
}

#[cfg(unix)]
async fn sync_dir(dir: &Path) -> Result<(), SinkError> {
    File::open(dir)
        .await
        .map_err(backend)?
        .sync_all()
        .await
        .map_err(backend)
}

#[cfg(not(unix))]
async fn sync_dir(_: &Path) -> Result<(), SinkError> {
    Ok(())
}

impl RecordingSink for FsSink {
    type Writer = FsWriter;

    async fn put(&self, key: &ObjectKey, body: Bytes) -> Result<(), SinkError> {
        let dest = self.path(key);
        let (mut file, partial, stop) = open_partial(&self.root, &dest).await?;
        file.write_all(&body).await.map_err(backend)?;
        commit(file, &partial, &dest, &stop).await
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
        let (file, partial, stop) = open_partial(&self.root, &dest).await?;
        Ok(FsWriter {
            file,
            partial,
            dest,
            stop,
        })
    }

    async fn list_prefixes(&self) -> Result<Vec<ObjectKey>, SinkError> {
        let mut entries = match fs::read_dir(&self.root).await {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(backend(e)),
        };
        let mut prefixes = Vec::new();
        while let Some(entry) = entries.next_entry().await.map_err(backend)? {
            if !entry.file_type().await.map_err(backend)?.is_dir() {
                continue;
            }
            if let Some(key) = entry
                .file_name()
                .to_str()
                .and_then(|name| ObjectKey::new(name).ok())
            {
                prefixes.push(key);
            }
        }
        Ok(prefixes)
    }

    async fn list(&self, prefix: &ObjectKey) -> Result<Vec<ObjectKey>, SinkError> {
        let mut keys = Vec::new();
        let mut pending = vec![prefix.as_str().to_owned()];
        while let Some(dir) = pending.pop() {
            let mut entries = match fs::read_dir(self.root.join(&dir)).await {
                Ok(entries) => entries,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(backend(e)),
            };
            while let Some(entry) = entries.next_entry().await.map_err(backend)? {
                let name = entry.file_name();
                let Some(name) = name.to_str() else {
                    continue;
                };
                let path = format!("{dir}/{name}");
                if entry.file_type().await.map_err(backend)?.is_dir() {
                    pending.push(path);
                } else if !name.ends_with(PARTIAL_SUFFIX) {
                    keys.extend(ObjectKey::new(&path));
                }
            }
        }
        Ok(keys)
    }

    async fn delete(&self, key: &ObjectKey) -> Result<(), SinkError> {
        let path = self.path(key);
        match fs::remove_file(&path).await {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(backend(e)),
        }
        // Directories only exist to hold objects: drop the ones left empty.
        for dir in path.ancestors().skip(1) {
            if dir == self.root || !dir.starts_with(&self.root) {
                break;
            }
            if fs::remove_dir(dir).await.is_err() {
                break;
            }
        }
        Ok(())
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
        commit(self.file, &self.partial, &self.dest, &self.stop).await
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
        for parent in [dir.path().join("r"), dir.path().join("r/tracks")] {
            let mut names = std::fs::read_dir(parent).unwrap();
            assert!(!names.any(|e| e
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(PARTIAL_SUFFIX)));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn objects_and_directories_are_private_to_the_owner() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("rec");
        let sink = FsSink::new(&root);
        let put = ObjectKey::new("r/manifest.json").unwrap();
        let streamed = ObjectKey::new("r/tracks/a.opus").unwrap();
        sink.put(&put, Bytes::from_static(b"{}")).await.unwrap();
        let mut writer = sink.create(&streamed).await.unwrap();
        writer.write(Bytes::from_static(b"ab")).await.unwrap();
        writer.finish().await.unwrap();
        let mode = |p: PathBuf| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(sink.path(&put)), FILE_MODE);
        assert_eq!(mode(sink.path(&streamed)), FILE_MODE);
        for d in [root.clone(), root.join("r"), root.join("r/tracks")] {
            assert_eq!(mode(d.clone()), DIR_MODE, "{}", d.display());
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_planted_symlink_at_the_old_partial_name_is_not_followed() {
        let dir = TempDir::new().unwrap();
        let outside = dir.path().join("outside");
        std::fs::write(&outside, b"untouched").unwrap();
        let root = dir.path().join("rec");
        std::fs::create_dir_all(root.join("r")).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("r/manifest.json.partial")).unwrap();
        let sink = FsSink::new(&root);
        let key = ObjectKey::new("r/manifest.json").unwrap();
        sink.put(&key, Bytes::from_static(b"{}")).await.unwrap();
        assert_eq!(std::fs::read(&outside).unwrap(), b"untouched");
        assert_eq!(sink.get(&key).await.unwrap(), Bytes::from_static(b"{}"));
    }

    #[tokio::test]
    async fn two_writers_on_one_key_get_distinct_partial_files() {
        let dir = TempDir::new().unwrap();
        let sink = FsSink::new(dir.path());
        let key = ObjectKey::new("r/a.opus").unwrap();
        let first = sink.create(&key).await.unwrap();
        let second = sink.create(&key).await.unwrap();
        assert_ne!(first.partial, second.partial);
        first.abort().await.unwrap();
        second.abort().await.unwrap();
    }

    #[test]
    fn syncs_every_directory_up_to_the_root() {
        let dest = Path::new("/data/rec/r/parts/p-0/00000.opus");
        let synced: Vec<&Path> = dirs_to_sync(dest, Path::new("/data/rec")).collect();
        assert_eq!(
            synced,
            [
                Path::new("/data/rec/r/parts/p-0"),
                Path::new("/data/rec/r/parts"),
                Path::new("/data/rec/r"),
                Path::new("/data/rec"),
            ]
        );
    }

    #[tokio::test]
    async fn syncs_up_to_the_first_existing_directory_when_the_root_is_new() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("a/b");
        let parent = root.join("r");
        let existing = existing_ancestor(&parent).await.unwrap();
        assert_eq!(sync_stop(&root, existing), dir.path());
        let existing = existing_ancestor(dir.path()).await.unwrap();
        assert_eq!(sync_stop(dir.path(), existing), dir.path());
    }

    #[tokio::test]
    async fn lists_top_level_prefixes_only() {
        let dir = TempDir::new().unwrap();
        let sink = FsSink::new(dir.path().join("rec"));
        assert!(sink.list_prefixes().await.unwrap().is_empty());
        for key in ["a/manifest.json", "a/parts/p-0/00000.opus", "b/x", "top"] {
            let key = ObjectKey::new(key).unwrap();
            sink.put(&key, Bytes::from_static(b"x")).await.unwrap();
        }
        let mut listed = sink.list_prefixes().await.unwrap();
        listed.sort();
        assert_eq!(
            listed,
            [ObjectKey::new("a").unwrap(), ObjectKey::new("b").unwrap()]
        );
    }

    #[tokio::test]
    async fn lists_objects_under_a_prefix_without_partial_files() {
        let dir = TempDir::new().unwrap();
        let sink = FsSink::new(dir.path());
        let key = |s: &str| ObjectKey::new(s).unwrap();
        assert!(sink.list(&key("a/parts")).await.unwrap().is_empty());
        for k in [
            "a/manifest.json",
            "a/parts/p-0/00000.opus",
            "a/parts/p-0/00001.opus",
            "a/parts/q-1/00000.opus",
            "b/parts/p-0/00000.opus",
        ] {
            sink.put(&key(k), Bytes::from_static(b"x")).await.unwrap();
        }
        let _writing = sink.create(&key("a/parts/p-0/00002.opus")).await.unwrap();
        let mut listed = sink.list(&key("a/parts")).await.unwrap();
        listed.sort();
        assert_eq!(
            listed,
            [
                key("a/parts/p-0/00000.opus"),
                key("a/parts/p-0/00001.opus"),
                key("a/parts/q-1/00000.opus"),
            ]
        );
    }

    #[tokio::test]
    async fn delete_removes_one_object_and_the_directories_it_emptied() {
        let dir = TempDir::new().unwrap();
        let sink = FsSink::new(dir.path());
        let key = |s: &str| ObjectKey::new(s).unwrap();
        for k in [
            "a/manifest.json",
            "a/parts/p-0/00000.opus",
            "a/parts/p-0/00001.opus",
        ] {
            sink.put(&key(k), Bytes::from_static(b"x")).await.unwrap();
        }
        sink.delete(&key("a/parts/p-0/00000.opus")).await.unwrap();
        sink.delete(&key("a/parts/p-0/00000.opus")).await.unwrap();
        assert!(dir.path().join("a/parts/p-0/00001.opus").exists());
        sink.delete(&key("a/parts/p-0/00001.opus")).await.unwrap();
        assert!(!dir.path().join("a/parts").exists());
        assert!(dir.path().join("a/manifest.json").exists());
        sink.delete(&key("a/manifest.json")).await.unwrap();
        assert!(dir.path().exists());
    }

    #[tokio::test]
    async fn puts_under_a_missing_root() {
        let dir = TempDir::new().unwrap();
        let sink = FsSink::new(dir.path().join("a/b"));
        let key = ObjectKey::new("r/parts/p-0/00000.opus").unwrap();
        sink.put(&key, Bytes::from_static(b"x")).await.unwrap();
        assert_eq!(sink.get(&key).await.unwrap(), Bytes::from_static(b"x"));
    }
}
