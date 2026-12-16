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
        /// The admitted participant.
        participant: ParticipantId,
        /// The room it joined.
        room_id: String,
    },
    /// A participant announced by `PeerConnected` left its rooms.
    PeerDisconnected {
        /// The participant that left.
        participant: ParticipantId,
        /// The rooms it left.
        rooms: Vec<String>,
    },
    /// An admitted join created the room. Sent before its `PeerConnected`.
    RoomCreated {
        /// The new room.
        room_id: String,
    },
    /// A room emptied because its last participant left.
    RoomDestroyed {
        /// The closed room.
        room_id: String,
    },
    /// A join was refused by the authentication hook. Sent on
    /// [`super::SeaMeetServer::rejection_events`] only.
    AuthRejected {
        /// The refused participant.
        participant: ParticipantId,
        /// The room it tried to join.
        room_id: String,
        /// The reason returned by the hook.
        reason: String,
    },
    /// A message was refused by the rate check. Sent on
    /// [`super::SeaMeetServer::rejection_events`] only.
    RateLimited {
        /// The rate-limited participant.
        participant: ParticipantId,
    },
    /// A client message was processed. Sent on
    /// [`super::SeaMeetServer::message_events`] only.
    MessageReceived {
        /// The sender.
        participant: ParticipantId,
        /// The message `type` tag.
        message_type: String,
    },
    /// A recording started capturing the room.
    #[cfg(feature = "recording")]
    RecordingStarted {
        /// The recording id.
        recording_id: RecordingId,
        /// The recorded room.
        room_id: String,
        /// The key of the recording manifest.
        manifest_key: ObjectKey,
    },
    /// A recording stopped and its files and final manifest are stored.
    #[cfg(feature = "recording")]
    RecordingFinished {
        /// The recording id.
        recording_id: RecordingId,
        /// The recorded room.
        room_id: String,
        /// The key of the final manifest.
        manifest_key: ObjectKey,
    },
    /// A recording failed; the chunks stored so far are kept. Storage and
    /// finalisation failures are retryable: pass `manifest_key` to
    /// [`super::SeaMeetServer::finalize_recording`] once the sink is healthy.
    #[cfg(feature = "recording")]
    RecordingFailed {
        /// The recording id.
        recording_id: RecordingId,
        /// The recorded room.
        room_id: String,
        /// The failure reason.
        reason: String,
        /// The key of the manifest to pass to finalisation.
        manifest_key: ObjectKey,
    },
}
