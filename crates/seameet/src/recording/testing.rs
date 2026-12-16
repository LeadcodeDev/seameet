use std::collections::BTreeMap;
use std::io;
use std::sync::{Arc, Mutex, MutexGuard};

use bytes::{Bytes, BytesMut};
use uuid::Uuid;

use super::key::ObjectKey;
use super::manifest::{Manifest, ManifestStatus, RecorderInfo};
use super::sink::{RecordingSink, SinkError, SinkWriter};
use crate::domain::{ParticipantId, RecordingId};

#[derive(Default)]
struct State {
    objects: BTreeMap<ObjectKey, Bytes>,
    ops: Vec<String>,
    fail_after: Option<usize>,
    failing_gets: usize,
    hanging: bool,
    max_write: usize,
    writes: usize,
}

#[derive(Clone, Default)]
pub(crate) struct MemorySink {
    state: Arc<Mutex<State>>,
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(|e| e.into_inner())
}

fn injected() -> SinkError {
    SinkError::Backend(Box::new(io::Error::other("injected failure")))
}

impl State {
    fn admit(&mut self) -> Result<(), SinkError> {
        match &mut self.fail_after {
            Some(0) => Err(injected()),
            Some(left) => {
                *left -= 1;
                Ok(())
            }
            None => Ok(()),
        }
    }
}

impl MemorySink {
    pub(crate) fn failing_after(successful_puts: usize) -> Self {
        let sink = Self::default();
        lock(&sink.state).fail_after = Some(successful_puts);
        sink
    }

    pub(crate) fn hanging() -> Self {
        let sink = Self::default();
        lock(&sink.state).hanging = true;
        sink
    }

    pub(crate) fn fail_gets(&self, gets: usize) {
        lock(&self.state).failing_gets = gets;
    }

    pub(crate) fn heal(&self) {
        let mut state = lock(&self.state);
        state.fail_after = None;
        state.failing_gets = 0;
        state.hanging = false;
    }

    pub(crate) fn keys(&self) -> Vec<String> {
        lock(&self.state)
            .objects
            .keys()
            .map(|k| k.as_str().to_owned())
            .collect()
    }

    pub(crate) fn object(&self, key: &str) -> Option<Bytes> {
        let key = ObjectKey::new(key).ok()?;
        lock(&self.state).objects.get(&key).cloned()
    }

    pub(crate) fn ops(&self) -> Vec<String> {
        lock(&self.state).ops.clone()
    }

    pub(crate) fn max_write_len(&self) -> usize {
        lock(&self.state).max_write
    }

    pub(crate) fn write_count(&self) -> usize {
        lock(&self.state).writes
    }
}

pub(crate) struct MemoryWriter {
    state: Arc<Mutex<State>>,
    key: ObjectKey,
    buf: BytesMut,
}

impl RecordingSink for MemorySink {
    type Writer = MemoryWriter;

    async fn put(&self, key: &ObjectKey, body: Bytes) -> Result<(), SinkError> {
        let hanging = {
            let mut state = lock(&self.state);
            state.ops.push(format!("put {key}"));
            state.hanging
        };
        if hanging {
            return std::future::pending().await;
        }
        let mut state = lock(&self.state);
        state.admit()?;
        state.objects.insert(key.clone(), body);
        Ok(())
    }

    async fn get(&self, key: &ObjectKey) -> Result<Bytes, SinkError> {
        let mut state = lock(&self.state);
        if state.failing_gets > 0 {
            state.failing_gets -= 1;
            return Err(injected());
        }
        state
            .objects
            .get(key)
            .cloned()
            .ok_or_else(|| SinkError::NotFound(key.clone()))
    }

    async fn create(&self, key: &ObjectKey) -> Result<MemoryWriter, SinkError> {
        let mut state = lock(&self.state);
        state.ops.push(format!("create {key}"));
        state.admit()?;
        Ok(MemoryWriter {
            state: Arc::clone(&self.state),
            key: key.clone(),
            buf: BytesMut::new(),
        })
    }

    async fn list_prefixes(&self) -> Result<Vec<ObjectKey>, SinkError> {
        let state = lock(&self.state);
        let mut prefixes: Vec<ObjectKey> = state
            .objects
            .keys()
            .filter_map(|k| k.as_str().split_once('/'))
            .filter_map(|(first, _)| ObjectKey::new(first).ok())
            .collect();
        prefixes.dedup();
        Ok(prefixes)
    }

    async fn list(&self, prefix: &ObjectKey) -> Result<Vec<ObjectKey>, SinkError> {
        let under = format!("{prefix}/");
        let state = lock(&self.state);
        Ok(state
            .objects
            .keys()
            .filter(|k| k.as_str().starts_with(&under))
            .cloned()
            .collect())
    }

    async fn delete(&self, key: &ObjectKey) -> Result<(), SinkError> {
        let mut state = lock(&self.state);
        state.ops.push(format!("delete {key}"));
        state.objects.remove(key);
        Ok(())
    }

    async fn delete_prefix(&self, prefix: &ObjectKey) -> Result<(), SinkError> {
        let mut state = lock(&self.state);
        state.ops.push(format!("delete {prefix}"));
        let under = format!("{prefix}/");
        state.objects.retain(|k, _| !k.as_str().starts_with(&under));
        Ok(())
    }
}

impl SinkWriter for MemoryWriter {
    async fn write(&mut self, chunk: Bytes) -> Result<(), SinkError> {
        let mut state = lock(&self.state);
        state.max_write = state.max_write.max(chunk.len());
        state.writes += 1;
        drop(state);
        self.buf.extend_from_slice(&chunk);
        Ok(())
    }

    async fn finish(self) -> Result<(), SinkError> {
        lock(&self.state)
            .objects
            .insert(self.key, self.buf.freeze());
        Ok(())
    }

    async fn abort(self) -> Result<(), SinkError> {
        Ok(())
    }
}

pub(crate) fn recording_manifest(recording_id: RecordingId) -> Manifest {
    Manifest {
        version: 1,
        recording_id,
        room_id: "r".into(),
        status: ManifestStatus::Recording,
        started_at: "2025-12-01T12:00:00.000Z".into(),
        ended_at: None,
        duration_ms: 0,
        stop_reason: None,
        interrupted: false,
        recorder: RecorderInfo {
            app_id: ParticipantId::new(Uuid::from_u128(0xaa)),
            fingerprint: "12345".into(),
        },
        failure: None,
        dropped_packets: 0,
        tracks_capped: false,
        tracks: Vec::new(),
        events: Vec::new(),
        lease: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn memory_sink_put_get_delete_prefix() {
        let sink = MemorySink::default();
        let key = |s: &str| ObjectKey::new(s).unwrap();
        for k in ["r/a", "r/b/c", "s/x"] {
            sink.put(&key(k), Bytes::from_static(b"v")).await.unwrap();
        }
        assert_eq!(
            sink.get(&key("r/a")).await.unwrap(),
            Bytes::from_static(b"v")
        );
        assert!(matches!(
            sink.get(&key("r/zz")).await,
            Err(SinkError::NotFound(_))
        ));
        assert_eq!(
            sink.list(&key("r")).await.unwrap(),
            [key("r/a"), key("r/b/c")]
        );
        sink.delete(&key("r/a")).await.unwrap();
        assert_eq!(sink.list(&key("r")).await.unwrap(), [key("r/b/c")]);
        sink.delete_prefix(&key("r")).await.unwrap();
        assert_eq!(sink.keys(), vec!["s/x".to_owned()]);
        assert_eq!(sink.ops().last().map(String::as_str), Some("delete r"));
        assert_eq!(sink.object("s/x"), Some(Bytes::from_static(b"v")));
    }
}
