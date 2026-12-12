use std::fmt;

use serde::{Deserialize, Serialize};

use super::sink::SinkError;
use crate::domain::{ParticipantId, RecordingId};

const MAX_KEY_LEN: usize = 512;

/// Validated object key relative to a sink root.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ObjectKey(Box<str>);

impl ObjectKey {
    /// Validates `key`: 1 to 512 bytes of `/`-separated non-empty segments
    /// made of `[A-Za-z0-9._-]`, none of them `.` or `..`.
    pub fn new(key: &str) -> Result<Self, SinkError> {
        let valid = (1..=MAX_KEY_LEN).contains(&key.len())
            && key.split('/').all(|segment| {
                !segment.is_empty()
                    && segment != "."
                    && segment != ".."
                    && segment
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
            });
        if valid {
            Ok(Self(key.into()))
        } else {
            Err(SinkError::InvalidKey(key.to_owned()))
        }
    }

    /// Returns the key as a string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ObjectKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl TryFrom<String> for ObjectKey {
    type Error = SinkError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(&value)
    }
}

impl From<ObjectKey> for String {
    fn from(key: ObjectKey) -> Self {
        key.0.into()
    }
}

fn layout(path: String) -> ObjectKey {
    ObjectKey(path.into_boxed_str())
}

pub(crate) fn recording_prefix(id: RecordingId) -> ObjectKey {
    layout(id.to_string())
}

pub(crate) fn manifest_key(id: RecordingId) -> ObjectKey {
    layout(format!("{id}/manifest.json"))
}

pub(crate) fn parts_prefix(id: RecordingId) -> ObjectKey {
    layout(format!("{id}/parts"))
}

pub(crate) fn chunk_key(
    id: RecordingId,
    pid: ParticipantId,
    segment: u32,
    chunk: u32,
) -> ObjectKey {
    layout(format!("{id}/parts/{pid}-{segment}/{chunk:05}.opus"))
}

/// Participant, segment and chunk index of a key built by [`chunk_key`].
pub(crate) fn parse_chunk_key(
    parts: &ObjectKey,
    key: &ObjectKey,
) -> Option<(ParticipantId, u32, u32)> {
    let rest = key.as_str().strip_prefix(parts.as_str())?;
    let (dir, file) = rest.strip_prefix('/')?.split_once('/')?;
    let (pid, segment) = dir.rsplit_once('-')?;
    let chunk = file.strip_suffix(".opus")?;
    Some((
        ParticipantId::new(pid.parse().ok()?),
        segment.parse().ok()?,
        chunk.parse().ok()?,
    ))
}

pub(crate) fn track_key(id: RecordingId, pid: ParticipantId) -> ObjectKey {
    layout(format!("{id}/{pid}.opus"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_layout_keys() {
        let id = RecordingId::random();
        let pid = ParticipantId::random();
        for key in [
            recording_prefix(id),
            manifest_key(id),
            parts_prefix(id),
            chunk_key(id, pid, 3, 7),
            track_key(id, pid),
        ] {
            assert_eq!(ObjectKey::new(key.as_str()).unwrap(), key);
        }
        assert!(chunk_key(id, pid, 3, 7).as_str().ends_with("-3/00007.opus"));
    }

    #[test]
    fn chunk_keys_parse_back() {
        let id = RecordingId::random();
        let pid = ParticipantId::random();
        let parts = parts_prefix(id);
        assert_eq!(
            parse_chunk_key(&parts, &chunk_key(id, pid, 3, 7)),
            Some((pid, 3, 7))
        );
        let other = parts_prefix(RecordingId::random());
        assert_eq!(parse_chunk_key(&other, &chunk_key(id, pid, 3, 7)), None);
        for bad in ["notes.txt", "p-0/00000.opus", "x/y/00000.opus"] {
            let key = ObjectKey::new(&format!("{parts}/{bad}")).unwrap();
            assert_eq!(parse_chunk_key(&parts, &key), None, "{bad}");
        }
        assert_eq!(parse_chunk_key(&parts, &track_key(id, pid)), None);
    }

    #[test]
    fn rejects_traversal_and_odd_characters() {
        let long = "a".repeat(513);
        for bad in [
            "",
            "/a",
            "a/",
            "a//b",
            "../a",
            "a/./b",
            "a b",
            "a\\b",
            long.as_str(),
        ] {
            assert!(
                matches!(ObjectKey::new(bad), Err(SinkError::InvalidKey(_))),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn serde_rejects_invalid_keys() {
        assert!(serde_json::from_str::<ObjectKey>("\"../a\"").is_err());
        let key: ObjectKey = serde_json::from_str("\"a/b.opus\"").unwrap();
        assert_eq!(serde_json::to_string(&key).unwrap(), "\"a/b.opus\"");
    }
}
