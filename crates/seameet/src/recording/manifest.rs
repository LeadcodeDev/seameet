use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::finalize::parse_rfc3339_millis;
use super::key::ObjectKey;
use super::recovery::RECOVERY_QUIET;
use crate::domain::{ParticipantId, RecordingId, Role};
use crate::RecordingStopReason;

fn is_false(v: &bool) -> bool {
    !*v
}

fn is_zero(v: &u64) -> bool {
    *v == 0
}

pub(crate) const LEASE_TTL: Duration = RECOVERY_QUIET;

/// Claim of one server process on an unfinished recording, until `expires_at`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Lease {
    /// Instance id of the process holding the lease.
    pub owner: Uuid,
    /// RFC 3339 UTC expiry with milliseconds.
    pub expires_at: String,
}

impl Lease {
    pub(crate) fn new(owner: Uuid, now: SystemTime) -> Self {
        Self {
            owner,
            expires_at: rfc3339_millis(now + LEASE_TTL),
        }
    }

    pub(crate) fn blocks(&self, instance: Uuid, now: SystemTime) -> bool {
        self.owner != instance
            && parse_rfc3339_millis(&self.expires_at).is_some_and(|expires| now < expires)
    }
}

/// Recording manifest stored as `{rid}/manifest.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Manifest {
    /// Schema version, currently 1.
    pub version: u32,
    /// Recording identifier.
    pub recording_id: RecordingId,
    /// Room that was recorded.
    pub room_id: String,
    /// Lifecycle status.
    pub status: ManifestStatus,
    /// RFC 3339 UTC start time with milliseconds.
    pub started_at: String,
    /// RFC 3339 UTC end time, set when the recording ends.
    pub ended_at: Option<String>,
    /// Last known end offset while recording, total duration once finished.
    pub duration_ms: u64,
    /// Why the recording stopped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<RecordingStopReason>,
    /// Whether the recording was cut short by a crash.
    #[serde(default, skip_serializing_if = "is_false")]
    pub interrupted: bool,
    /// The recorder app.
    pub recorder: RecorderInfo,
    /// Failure description, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<String>,
    /// Packets dropped because the recorder could not keep up.
    pub dropped_packets: u64,
    /// Whether participants were left out because the recording reached its
    /// track limit.
    #[serde(default, skip_serializing_if = "is_false")]
    pub tracks_capped: bool,
    /// One entry per recorded participant.
    pub tracks: Vec<Track>,
    /// Room events relative to the recording start.
    pub events: Vec<Event>,
    /// Process currently recording or finalising, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease: Option<Lease>,
}

/// Identity of the recorder app.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct RecorderInfo {
    /// App participant id.
    pub app_id: ParticipantId,
    /// Key fingerprint of the recorder.
    pub fingerprint: String,
}

/// A recorded participant.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Track {
    /// Participant id.
    pub participant_id: ParticipantId,
    /// Display name at join time.
    pub display_name: Option<String>,
    /// Participant role.
    pub role: Role,
    /// Track status.
    pub status: TrackStatus,
    /// Whether the audio was end-to-end encrypted.
    pub e2ee: bool,
    /// Final audio file, set by finalisation.
    pub file: Option<ObjectKey>,
    /// Track duration, 0 until finalised.
    pub duration_ms: u64,
    /// Offset of the first written audio packet.
    pub first_decrypted_ms: Option<u64>,
    /// Intervals during which the participant was in the room.
    pub presence: Vec<Presence>,
    /// Packets received.
    pub packets: u64,
    /// Packets discarded: no key, failed decrypt, malformed, late or rate-limited.
    pub discarded_packets: u64,
    /// Audio lost, in milliseconds: missing or unreadable chunks, and audio
    /// past the end of the recording.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub lost_ms: u64,
    /// Intervals during which audio was received but could not be decrypted,
    /// for example after a key rotation the recorder missed. The file holds
    /// silence there.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub undecryptable: Vec<Gap>,
    /// Uploaded parts, listed until finalisation has deleted them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub segments: Vec<Segment>,
}

/// An interval of presence in the room.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Presence {
    /// Start offset.
    pub from_ms: u64,
    /// End offset, open while the participant is present.
    pub to_ms: Option<u64>,
}

/// An interval of lost audio.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Gap {
    /// Offset of the first lost frame.
    pub from_ms: u64,
    /// Offset of the last lost frame.
    pub to_ms: u64,
}

/// A contiguous run of uploaded chunks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Segment {
    /// Segment index from 0.
    pub index: u32,
    /// Start offset.
    pub start_ms: u64,
    /// Uploaded chunks in order.
    pub chunks: Vec<Chunk>,
}

/// An uploaded chunk.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Chunk {
    /// Object key of the chunk.
    pub key: ObjectKey,
    /// Sample count at 48 kHz.
    pub samples: u64,
}

/// A room event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Event {
    /// Offset from the recording start.
    pub t_ms: u64,
    /// Event kind.
    #[serde(rename = "type")]
    pub kind: EventKind,
    /// Participant concerned.
    pub participant_id: ParticipantId,
}

/// Lifecycle status of a recording.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ManifestStatus {
    /// In progress.
    Recording,
    /// Finalised.
    Complete,
    /// Ended with a failure.
    Failed,
}

/// Status of a track.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum TrackStatus {
    /// Audio was recorded.
    Ok,
    /// No audio could be decrypted.
    Undecryptable,
    /// The recorder stopped recording this participant because it exceeded
    /// the limits of a track; audio recorded before that is kept.
    Dropped,
}

/// Kind of room event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum EventKind {
    /// Participant joined.
    Join,
    /// Participant left.
    Leave,
    /// Participant muted.
    Mute,
    /// Participant unmuted.
    Unmute,
}

pub(crate) fn rfc3339_millis(t: SystemTime) -> String {
    let ms = t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis());
    let days = (ms / 86_400_000) as i64;
    let rem = ms % 86_400_000;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        rem / 3_600_000,
        rem / 60_000 % 60,
        rem / 1_000 % 60,
        rem % 1_000
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};
    use std::time::{Duration, UNIX_EPOCH};
    use uuid::Uuid;

    fn pid(n: u128) -> ParticipantId {
        ParticipantId::new(Uuid::from_u128(n))
    }

    fn rid() -> RecordingId {
        serde_json::from_value(json!(Uuid::from_u128(1).to_string())).expect("rid")
    }

    fn key(s: &str) -> ObjectKey {
        ObjectKey::new(s).expect("key")
    }

    fn base(status: ManifestStatus) -> Manifest {
        Manifest {
            version: 1,
            recording_id: rid(),
            room_id: "r".into(),
            status,
            started_at: "2025-12-01T12:00:00.000Z".into(),
            ended_at: None,
            duration_ms: 0,
            stop_reason: None,
            interrupted: false,
            recorder: RecorderInfo {
                app_id: pid(0xaa),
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

    fn track() -> Track {
        Track {
            participant_id: pid(0x0a),
            display_name: Some("Awen".into()),
            role: Role::Host,
            status: TrackStatus::Ok,
            e2ee: true,
            file: None,
            duration_ms: 0,
            first_decrypted_ms: None,
            presence: vec![Presence {
                from_ms: 0,
                to_ms: None,
            }],
            packets: 0,
            discarded_packets: 0,
            lost_ms: 0,
            undecryptable: Vec::new(),
            segments: Vec::new(),
        }
    }

    #[test]
    fn a_manifest_without_lease_still_parses() {
        let mut value = serde_json::to_value(base(ManifestStatus::Recording)).expect("ser");
        assert!(!value.as_object().expect("obj").contains_key("lease"));
        let parsed: Manifest = serde_json::from_value(value.clone()).expect("de");
        assert_eq!(parsed.lease, None);
        value["lease"] = json!({"owner": Uuid::from_u128(7).to_string(), "expires_at": "2025-12-01T12:02:00.000Z"});
        let leased: Manifest = serde_json::from_value(value).expect("de");
        assert_eq!(leased.lease.expect("lease").owner, Uuid::from_u128(7));
    }

    #[test]
    fn rfc3339_vectors() {
        let at = |ms| UNIX_EPOCH + Duration::from_millis(ms);
        assert_eq!(rfc3339_millis(UNIX_EPOCH), "1970-01-01T00:00:00.000Z");
        assert_eq!(
            rfc3339_millis(at(1_764_590_400_000)),
            "2025-12-01T12:00:00.000Z"
        );
        assert_eq!(
            rfc3339_millis(at(1_709_251_199_999)),
            "2024-02-29T23:59:59.999Z"
        );
    }

    #[test]
    fn manifest_wire_shape() {
        let rid_s = Uuid::from_u128(1).to_string();
        let p = Uuid::from_u128(0x0a).to_string();
        let file = format!("{rid_s}/{p}.opus");
        let mut m = base(ManifestStatus::Complete);
        m.ended_at = Some("2025-12-01T12:00:03.000Z".into());
        m.duration_ms = 3000;
        m.stop_reason = Some(RecordingStopReason::Stopped);
        let mut t = track();
        t.file = Some(key(&file));
        t.duration_ms = 3000;
        t.first_decrypted_ms = Some(40);
        t.presence[0].to_ms = Some(3000);
        t.packets = 148;
        t.discarded_packets = 2;
        m.tracks.push(t);
        m.events.push(Event {
            t_ms: 0,
            kind: EventKind::Join,
            participant_id: pid(0x0a),
        });
        m.recorder.fingerprint = "12345 ".into();
        let expected = json!({
            "version": 1,
            "recording_id": rid_s,
            "room_id": "r",
            "status": "complete",
            "started_at": "2025-12-01T12:00:00.000Z",
            "ended_at": "2025-12-01T12:00:03.000Z",
            "duration_ms": 3000,
            "stop_reason": "stopped",
            "recorder": {"app_id": Uuid::from_u128(0xaa).to_string(), "fingerprint": "12345 "},
            "dropped_packets": 0,
            "tracks": [{
                "participant_id": p,
                "display_name": "Awen",
                "role": "host",
                "status": "ok",
                "e2ee": true,
                "file": file,
                "duration_ms": 3000,
                "first_decrypted_ms": 40,
                "presence": [{"from_ms": 0, "to_ms": 3000}],
                "packets": 148,
                "discarded_packets": 2
            }],
            "events": [{"t_ms": 0, "type": "join", "participant_id": p}]
        });
        let value = serde_json::to_value(&m).expect("ser");
        assert_eq!(value, expected);
        assert_eq!(serde_json::from_value::<Manifest>(value).expect("de"), m);
    }

    #[test]
    fn working_fields_are_omitted_when_empty() {
        let mut m = base(ManifestStatus::Recording);
        m.tracks.push(track());
        let value = serde_json::to_value(&m).expect("ser");
        let top = value.as_object().expect("obj");
        for k in ["interrupted", "failure", "stop_reason", "tracks_capped"] {
            assert!(!top.contains_key(k), "{k}");
        }
        let t = value["tracks"][0].as_object().expect("obj");
        for k in ["segments", "lost_ms", "undecryptable"] {
            assert!(!t.contains_key(k), "{k}");
        }
    }

    #[test]
    fn undecryptable_intervals_are_listed_per_track() {
        let mut m = base(ManifestStatus::Complete);
        let mut t = track();
        t.undecryptable.push(Gap {
            from_ms: 2_000,
            to_ms: 13_980,
        });
        m.tracks.push(t);
        let value = serde_json::to_value(&m).expect("ser");
        assert_eq!(
            value["tracks"][0]["undecryptable"],
            json!([{"from_ms": 2000, "to_ms": 13980}])
        );
        assert_eq!(serde_json::from_value::<Manifest>(value).expect("de"), m);
    }

    #[test]
    fn limits_are_flagged() {
        let mut m = base(ManifestStatus::Recording);
        m.tracks_capped = true;
        let mut t = track();
        t.status = TrackStatus::Dropped;
        m.tracks.push(t);
        let value = serde_json::to_value(&m).expect("ser");
        assert_eq!(value["tracks_capped"], true);
        assert_eq!(value["tracks"][0]["status"], "dropped");
        assert_eq!(serde_json::from_value::<Manifest>(value).expect("de"), m);
    }

    #[test]
    fn recording_manifest_lists_segments() {
        let rid_s = Uuid::from_u128(1).to_string();
        let p = Uuid::from_u128(0x0a);
        let chunk = format!("{rid_s}/parts/{p}-0/00000.opus");
        let mut m = base(ManifestStatus::Recording);
        let mut t = track();
        t.segments.push(Segment {
            index: 0,
            start_ms: 0,
            chunks: vec![Chunk {
                key: key(&chunk),
                samples: 960,
            }],
        });
        m.tracks.push(t);
        let value: Value = serde_json::to_value(&m).expect("ser");
        assert_eq!(value["status"], "recording");
        assert_eq!(
            value["tracks"][0]["segments"],
            json!([{"index": 0, "start_ms": 0, "chunks": [{"key": chunk, "samples": 960}]}])
        );
        assert_eq!(serde_json::from_value::<Manifest>(value).expect("de"), m);
    }
}
