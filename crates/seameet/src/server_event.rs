use crate::domain::ParticipantId;
#[cfg(feature = "recording")]
use crate::domain::RecordingId;
#[cfg(feature = "recording")]
use crate::recording::ObjectKey;

/// Events emitted by [`super::SeaMeetServer`] during its lifetime.
///
/// Subscribe via [`super::SeaMeetServer::events`]. The channel is backed by
/// [`tokio::sync::broadcast`], so lagged receivers simply miss events — the
/// server is never blocked.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum ServerEvent {
    /// A join was admitted and the participant is in the room.
    PeerConnected {
        participant: ParticipantId,
        room_id: String,
    },
    /// A participant announced by `PeerConnected` left its rooms.
    PeerDisconnected {
        participant: ParticipantId,
        rooms: Vec<String>,
    },
    /// An admitted join created the room. Sent before its `PeerConnected`.
    RoomCreated {
        room_id: String,
    },
    RoomDestroyed {
        room_id: String,
    },
    /// A join was refused by the authentication hook. Sent on
    /// [`super::SeaMeetServer::rejection_events`] only.
    AuthRejected {
        participant: ParticipantId,
        room_id: String,
        reason: String,
    },
    /// A message was refused by the rate check. Sent on
    /// [`super::SeaMeetServer::rejection_events`] only.
    RateLimited {
        participant: ParticipantId,
    },
    /// A client message was processed. Sent on
    /// [`super::SeaMeetServer::message_events`] only.
    MessageReceived {
        participant: ParticipantId,
        message_type: String,
    },
    /// A recording started capturing the room.
    #[cfg(feature = "recording")]
    RecordingStarted {
        recording_id: RecordingId,
        room_id: String,
        manifest_key: ObjectKey,
    },
    /// A recording stopped and its files and final manifest are stored.
    #[cfg(feature = "recording")]
    RecordingFinished {
        recording_id: RecordingId,
        room_id: String,
        manifest_key: ObjectKey,
    },
    /// A recording failed; the chunks stored so far are kept. Storage and
    /// finalisation failures are retryable: pass `manifest_key` to
    /// [`super::SeaMeetServer::finalize_recording`] once the sink is healthy.
    #[cfg(feature = "recording")]
    RecordingFailed {
        recording_id: RecordingId,
        room_id: String,
        reason: String,
        manifest_key: ObjectKey,
    },
}
