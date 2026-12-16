use std::collections::HashMap;

use crate::domain::{ParticipantId, RecordingId, Role};
use serde::{Deserialize, Serialize};

/// Status of a single participant within a room, used in `RoomStatus` snapshots.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[non_exhaustive]
pub struct ParticipantStatus {
    /// The participant id.
    pub id: ParticipantId,
    /// The name shown to other participants, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// Whether the microphone is muted.
    pub audio_muted: bool,
    /// Whether the camera is off.
    pub video_muted: bool,
    /// Whether a screen share is active.
    pub screen_sharing: bool,
    /// Whether the participant announced an E2EE key.
    #[serde(default)]
    pub e2ee: bool,
    /// The participant's role in the room.
    #[serde(default)]
    pub role: Role,
}

/// A connected app (a system identity) listed in `RoomStatus` snapshots.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AppStatus {
    /// The app's participant id.
    pub id: ParticipantId,
    /// The app's name.
    pub name: String,
    /// What the app does in the room.
    pub purpose: String,
}

/// An active room recording, listed in `RoomStatus` snapshots.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RoomRecording {
    /// The recording id.
    pub recording_id: RecordingId,
    /// Milliseconds since the recording started.
    pub elapsed_ms: u64,
}

/// Why a room recording stopped.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RecordingStopReason {
    /// A host stopped it.
    Stopped,
    /// The room closed.
    RoomClosed,
    /// The recorder failed.
    Failed,
}

/// Messages exchanged over the signaling channel.
///
/// Every variant except [`Error`](SdpMessage::Error) carries a `room_id`.
/// A connection joins exactly one room: a second `join` on the same
/// connection is answered with an `error` (code 409) and changes nothing.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum SdpMessage {
    /// Request to join a room.
    Join {
        /// The joining participant.
        participant: ParticipantId,
        /// Target room identifier.
        room_id: String,
        /// Optional human-readable name for this participant.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        display_name: Option<String>,
        /// Optional authentication token. Validated by the server's `on_authenticate` hook
        /// if the server provides a custom implementation.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        token: Option<String>,
        /// Signaling protocol version the client speaks. A client that
        /// omits it is taken to speak version 1.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        protocol: Option<u32>,
    },
    /// Notification that a participant has left a room.
    Leave {
        /// The departing participant.
        participant: ParticipantId,
        /// The room being left.
        room_id: String,
    },
    /// SDP offer sent by a participant.
    Offer {
        /// Sender of the offer.
        from: ParticipantId,
        /// Optional target; `None` means broadcast.
        to: Option<ParticipantId>,
        /// The room this offer belongs to.
        room_id: String,
        /// The SDP payload.
        sdp: String,
    },
    /// SDP answer in response to an offer.
    Answer {
        /// Sender of the answer.
        from: ParticipantId,
        /// Target participant.
        to: ParticipantId,
        /// The room this answer belongs to.
        room_id: String,
        /// The SDP payload.
        sdp: String,
    },
    /// ICE candidate for connectivity checks.
    IceCandidate {
        /// Sender of the candidate.
        from: ParticipantId,
        /// Target participant.
        to: ParticipantId,
        /// The room this candidate belongs to.
        room_id: String,
        /// The ICE candidate string.
        candidate: String,
        /// SDP media identifier.
        sdp_mid: Option<String>,
        /// SDP media line index.
        sdp_mline_index: Option<u16>,
    },
    /// Sent by the server to indicate room readiness.
    Ready {
        /// The room that is ready.
        room_id: String,
        /// Whether this peer should initiate the offer.
        initiator: bool,
        /// List of peers already present in the room.
        #[serde(default)]
        peers: Vec<ParticipantId>,
        /// Display names of the existing peers, keyed by participant ID.
        #[serde(default, skip_serializing_if = "HashMap::is_empty")]
        display_names: HashMap<String, String>,
        /// Signaling protocol version the server speaks; 0 from a server
        /// older than the field.
        #[serde(default)]
        protocol: u32,
    },
    /// Emitted by the client when a screen share starts.
    ScreenShareStarted {
        /// The participant sharing their screen.
        from: ParticipantId,
        /// The room this share belongs to.
        room_id: String,
        /// Client-assigned track identifier.
        track_id: u32,
    },
    /// Emitted by the client when a screen share stops.
    ScreenShareStopped {
        /// The participant that stopped sharing.
        from: ParticipantId,
        /// The room this share belongs to.
        room_id: String,
        /// Track identifier that was stopped.
        track_id: u32,
    },
    /// Emitted by the client when they mute their microphone.
    MuteAudio {
        /// The participant muting.
        from: ParticipantId,
        /// The room this applies to.
        room_id: String,
    },
    /// Emitted by the client when they unmute their microphone.
    UnmuteAudio {
        /// The participant unmuting.
        from: ParticipantId,
        /// The room this applies to.
        room_id: String,
    },
    /// Emitted by the client when they mute their camera.
    MuteVideo {
        /// The participant muting.
        from: ParticipantId,
        /// The room this applies to.
        room_id: String,
    },
    /// Emitted by the client when they unmute their camera.
    UnmuteVideo {
        /// The participant unmuting.
        from: ParticipantId,
        /// The room this applies to.
        room_id: String,
    },
    /// Emitted by the client when they change video settings.
    VideoConfigChanged {
        /// The participant changing config.
        from: ParticipantId,
        /// The room this applies to.
        room_id: String,
        /// Video width in pixels.
        width: u32,
        /// Video height in pixels.
        height: u32,
        /// Frames per second.
        fps: u32,
    },
    /// Sent by the server to request the client to renegotiate with more slots.
    RequestRenegotiation {
        /// The room this request belongs to.
        room_id: String,
        /// Number of additional slots (audio+video pairs) needed.
        needed_slots: u32,
    },
    /// Client → server: ask the SFU to PLI a specific peer's encoder so a fresh
    /// keyframe is produced. Used by E2EE: a late joiner emits this after the
    /// peer's sender key has been installed in its decryption worker, so the
    /// next decoded keyframe is no longer dropped for "no key yet".
    RequestKeyframe {
        /// The participant making the request.
        from: ParticipantId,
        /// The participant whose encoder should produce a fresh keyframe.
        target: ParticipantId,
        /// The room this request belongs to.
        room_id: String,
    },
    /// Client → server: the sources whose camera video this participant does
    /// not want to receive. Replaces the previous list.
    VideoSubscription {
        /// The participant making the request.
        from: ParticipantId,
        /// The room this request belongs to.
        room_id: String,
        /// Sources whose camera video is paused for `from`.
        paused: Vec<ParticipantId>,
    },
    /// Server-driven snapshot of all participants' media state in a room.
    RoomStatus {
        /// The room this status belongs to.
        room_id: String,
        /// Status of every participant in the room.
        participants: Vec<ParticipantStatus>,
        /// Server-side enforcement flag. When true, the SFU will disconnect
        /// any participant that does not emit an `e2ee_public_key` within
        /// the join window. Clients should refuse to render media for
        /// peers without E2EE state when this is true.
        #[serde(default)]
        e2ee_required: bool,
        /// Apps attached to the room. Omitted when there are none.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        apps: Vec<AppStatus>,
        /// The active recording. Omitted when the room is not recorded.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        recording: Option<RoomRecording>,
    },
    /// Server-driven: an app was attached to the room.
    AppAttached {
        /// The room the app was attached to.
        room_id: String,
        /// The attached app.
        app: AppStatus,
    },
    /// Server-driven: an app was detached from the room.
    AppDetached {
        /// The room the app was detached from.
        room_id: String,
        /// The detached app.
        app_id: ParticipantId,
    },
    /// Client → server: a host asks to start recording the room.
    StartRecording {
        /// The requesting host.
        from: ParticipantId,
        /// The room to record.
        room_id: String,
    },
    /// Client → server: a host asks to stop recording the room.
    StopRecording {
        /// The requesting host.
        from: ParticipantId,
        /// The recorded room.
        room_id: String,
    },
    /// Server-driven: the room is being recorded.
    RecordingStarted {
        /// The recorded room.
        room_id: String,
        /// The active recording.
        recording: RoomRecording,
    },
    /// Server-driven: the room recording stopped.
    RecordingStopped {
        /// The recorded room.
        room_id: String,
        /// The stopped recording.
        recording_id: RecordingId,
        /// Why it stopped.
        reason: RecordingStopReason,
    },
    /// E2EE: broadcasts a participant's ECDH public key to the room.
    E2eePublicKey {
        /// The participant sharing their public key.
        from: ParticipantId,
        /// The room this applies to.
        room_id: String,
        /// Base64-encoded ECDH P-256 public key.
        public_key: String,
        /// Base64-encoded ECDSA P-256 identity key of the sender, stable for
        /// its session.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        identity_key: Option<String>,
        /// Base64-encoded ECDSA signature by `identity_key` over the raw
        /// `public_key` bytes followed by the UTF-8 `from` id.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
    /// E2EE: sends an encrypted sender key to a specific participant.
    E2eeSenderKey {
        /// The participant sending their sender key.
        from: ParticipantId,
        /// The target participant.
        to: ParticipantId,
        /// The room this applies to.
        room_id: String,
        /// Base64-encoded encrypted sender key.
        encrypted_key: String,
        /// Key generation identifier.
        key_id: u32,
    },
    /// E2EE: notifies the room of a key rotation.
    E2eeKeyRotation {
        /// The participant rotating their key.
        from: ParticipantId,
        /// The room this applies to.
        room_id: String,
        /// New key generation identifier.
        key_id: u32,
    },
    /// Chat message broadcast to all room members.
    ChatMessage {
        /// The sender.
        from: ParticipantId,
        /// The room this message belongs to.
        room_id: String,
        /// Display name of the sender (for UI rendering).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        display_name: Option<String>,
        /// The text content of the message (plaintext or Base64 ciphertext when encrypted).
        content: String,
        /// Unix timestamp in milliseconds.
        timestamp: u64,
        /// Whether this message is E2EE-encrypted.
        #[serde(default)]
        encrypted: bool,
        /// Key generation identifier (present when encrypted).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        key_id: Option<u32>,
    },
    /// Active speaker notification broadcast by the server.
    ActiveSpeaker {
        /// The room this applies to.
        room_id: String,
        /// The participant currently speaking (loudest).
        speaker: ParticipantId,
        /// Audio level (0 = silence, 127 = loudest).
        level: u8,
    },
    /// Server → a specific receiver: the sharer `from`'s screen-share RTP is being
    /// forwarded on transceiver `mid` for THIS receiver. The client binds its screen
    /// tile to exactly this mid instead of guessing.
    ScreenShareRouted {
        /// The participant sharing their screen.
        from: ParticipantId,
        /// The transceiver mid on which this receiver will receive the screen RTP.
        mid: String,
        /// The room this share belongs to.
        room_id: String,
    },
    /// Error response from the server.
    /// Server → client: the receiver mids that carry a source's audio and
    /// video. Sent each time the SFU creates or changes that source's slot.
    SourceRouted {
        /// The participant whose media is carried.
        from: ParticipantId,
        /// Target room.
        room_id: String,
        /// Mid of the receiver's audio transceiver for this source.
        audio_mid: String,
        /// Mid of the receiver's video transceiver for this source.
        video_mid: String,
    },
    /// Server → client: the bandwidth estimate for this participant's
    /// uplink, so the client can cap its encoder bitrate.
    BweUpdate {
        /// Estimated maximum bitrate, in bits per second.
        max_bitrate_bps: u64,
    },
    /// Server to client: an error with a numeric code and a message.
    Error {
        /// Error code.
        code: u16,
        /// Human-readable error message.
        message: String,
    },
}

impl SdpMessage {
    /// Returns the `room_id` of the message, or `None` for [`Error`](SdpMessage::Error).
    pub fn room_id(&self) -> Option<&str> {
        match self {
            Self::Join { room_id, .. }
            | Self::Leave { room_id, .. }
            | Self::Offer { room_id, .. }
            | Self::Answer { room_id, .. }
            | Self::IceCandidate { room_id, .. }
            | Self::Ready { room_id, .. }
            | Self::ScreenShareStarted { room_id, .. }
            | Self::ScreenShareStopped { room_id, .. }
            | Self::MuteAudio { room_id, .. }
            | Self::UnmuteAudio { room_id, .. }
            | Self::MuteVideo { room_id, .. }
            | Self::UnmuteVideo { room_id, .. }
            | Self::VideoConfigChanged { room_id, .. }
            | Self::RequestRenegotiation { room_id, .. }
            | Self::RequestKeyframe { room_id, .. }
            | Self::VideoSubscription { room_id, .. }
            | Self::RoomStatus { room_id, .. }
            | Self::AppAttached { room_id, .. }
            | Self::AppDetached { room_id, .. }
            | Self::StartRecording { room_id, .. }
            | Self::StopRecording { room_id, .. }
            | Self::RecordingStarted { room_id, .. }
            | Self::RecordingStopped { room_id, .. }
            | Self::E2eePublicKey { room_id, .. }
            | Self::E2eeSenderKey { room_id, .. }
            | Self::E2eeKeyRotation { room_id, .. }
            | Self::ChatMessage { room_id, .. }
            | Self::ActiveSpeaker { room_id, .. }
            | Self::ScreenShareRouted { room_id, .. }
            | Self::SourceRouted { room_id, .. } => Some(room_id),
            Self::Error { .. } | Self::BweUpdate { .. } => None,
        }
    }

    /// Stable string tag for the variant — matches the `type` discriminator
    /// produced by serde. Cheap to call, suitable for log fields.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Join { .. } => "join",
            Self::Leave { .. } => "leave",
            Self::Offer { .. } => "offer",
            Self::Answer { .. } => "answer",
            Self::IceCandidate { .. } => "ice_candidate",
            Self::Ready { .. } => "ready",
            Self::ScreenShareStarted { .. } => "screen_share_started",
            Self::ScreenShareStopped { .. } => "screen_share_stopped",
            Self::MuteAudio { .. } => "mute_audio",
            Self::UnmuteAudio { .. } => "unmute_audio",
            Self::MuteVideo { .. } => "mute_video",
            Self::UnmuteVideo { .. } => "unmute_video",
            Self::VideoConfigChanged { .. } => "video_config_changed",
            Self::RequestRenegotiation { .. } => "request_renegotiation",
            Self::RequestKeyframe { .. } => "request_keyframe",
            Self::VideoSubscription { .. } => "video_subscription",
            Self::RoomStatus { .. } => "room_status",
            Self::AppAttached { .. } => "app_attached",
            Self::AppDetached { .. } => "app_detached",
            Self::StartRecording { .. } => "start_recording",
            Self::StopRecording { .. } => "stop_recording",
            Self::RecordingStarted { .. } => "recording_started",
            Self::RecordingStopped { .. } => "recording_stopped",
            Self::E2eePublicKey { .. } => "e2ee_public_key",
            Self::E2eeSenderKey { .. } => "e2ee_sender_key",
            Self::E2eeKeyRotation { .. } => "e2ee_key_rotation",
            Self::ChatMessage { .. } => "chat_message",
            Self::ActiveSpeaker { .. } => "active_speaker",
            Self::ScreenShareRouted { .. } => "screen_share_routed",
            Self::SourceRouted { .. } => "source_routed",
            Self::BweUpdate { .. } => "bwe_update",
            Self::Error { .. } => "error",
        }
    }

    /// The participant a client message claims to come from.
    ///
    /// `None` for variants only the server sends.
    pub fn sender(&self) -> Option<ParticipantId> {
        match self {
            Self::Join { participant, .. } | Self::Leave { participant, .. } => Some(*participant),
            Self::Offer { from, .. }
            | Self::Answer { from, .. }
            | Self::IceCandidate { from, .. }
            | Self::ScreenShareStarted { from, .. }
            | Self::ScreenShareStopped { from, .. }
            | Self::MuteAudio { from, .. }
            | Self::UnmuteAudio { from, .. }
            | Self::MuteVideo { from, .. }
            | Self::UnmuteVideo { from, .. }
            | Self::VideoConfigChanged { from, .. }
            | Self::RequestKeyframe { from, .. }
            | Self::VideoSubscription { from, .. }
            | Self::StartRecording { from, .. }
            | Self::StopRecording { from, .. }
            | Self::E2eePublicKey { from, .. }
            | Self::E2eeSenderKey { from, .. }
            | Self::E2eeKeyRotation { from, .. }
            | Self::ChatMessage { from, .. } => Some(*from),
            Self::Ready { .. }
            | Self::RequestRenegotiation { .. }
            | Self::RoomStatus { .. }
            | Self::AppAttached { .. }
            | Self::AppDetached { .. }
            | Self::RecordingStarted { .. }
            | Self::RecordingStopped { .. }
            | Self::ActiveSpeaker { .. }
            | Self::ScreenShareRouted { .. }
            | Self::SourceRouted { .. }
            | Self::BweUpdate { .. }
            | Self::Error { .. } => None,
        }
    }

    /// The participant a client message is addressed to, if any.
    pub fn target(&self) -> Option<ParticipantId> {
        match self {
            Self::Offer { to, .. } => *to,
            Self::Answer { to, .. }
            | Self::IceCandidate { to, .. }
            | Self::E2eeSenderKey { to, .. } => Some(*to),
            Self::RequestKeyframe { target, .. } => Some(*target),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::ParticipantId;

    fn id_a() -> ParticipantId {
        ParticipantId::new(uuid::Uuid::nil())
    }

    fn id_b() -> ParticipantId {
        ParticipantId::new(uuid::Uuid::from_u128(1))
    }

    #[test]
    fn bwe_update_keeps_its_wire_shape() {
        let msg = SdpMessage::BweUpdate {
            max_bitrate_bps: 1_500_000,
        };
        let json = serde_json::to_string(&msg).unwrap();
        assert_eq!(json, r#"{"type":"bwe_update","max_bitrate_bps":1500000}"#);
        assert_eq!(serde_json::from_str::<SdpMessage>(&json).unwrap(), msg);
        assert_eq!(msg.kind(), "bwe_update");
        assert_eq!(msg.sender(), None);
    }

    #[test]
    fn test_sdp_message_serde() {
        let messages = vec![
            SdpMessage::Offer {
                from: id_a(),
                to: Some(id_b()),
                room_id: "r1".into(),
                sdp: "v=0\r\n".into(),
            },
            SdpMessage::Answer {
                from: id_b(),
                to: id_a(),
                room_id: "r1".into(),
                sdp: "v=0\r\n".into(),
            },
            SdpMessage::IceCandidate {
                from: id_a(),
                to: id_b(),
                room_id: "r1".into(),
                candidate: "candidate:1 1 udp 2130706431 10.0.0.1 5000 typ host".into(),
                sdp_mid: Some("0".into()),
                sdp_mline_index: Some(0),
            },
            SdpMessage::Join {
                participant: id_a(),
                room_id: "room-42".into(),
                display_name: None,
                token: None,
                protocol: None,
            },
            SdpMessage::Leave {
                participant: id_a(),
                room_id: "room-42".into(),
            },
            SdpMessage::Ready {
                room_id: "r1".into(),
                initiator: true,
                peers: vec![],
                display_names: HashMap::new(),
                protocol: 0,
            },
            SdpMessage::RequestRenegotiation {
                room_id: "r1".into(),
                needed_slots: 3,
            },
            SdpMessage::Error {
                code: 404,
                message: "not found".into(),
            },
        ];

        for msg in &messages {
            let json = serde_json::to_string(msg).expect("serialize");
            let back: SdpMessage = serde_json::from_str(&json).expect("deserialize");
            assert_eq!(&back, msg);
        }
    }

    #[test]
    fn test_serde_tag_field() {
        let msg = SdpMessage::Join {
            participant: id_a(),
            room_id: "test".into(),
            display_name: None,
            token: None,
            protocol: None,
        };
        let json = serde_json::to_string(&msg).expect("serialize");
        assert!(json.contains("\"type\":\"join\""));
    }

    #[test]
    fn test_sdp_message_room_id() {
        assert_eq!(
            SdpMessage::Join {
                participant: id_a(),
                room_id: "r1".into(),
                display_name: None,
                token: None,
                protocol: None,
            }
            .room_id(),
            Some("r1")
        );
        assert_eq!(
            SdpMessage::Leave {
                participant: id_a(),
                room_id: "r2".into()
            }
            .room_id(),
            Some("r2")
        );
        assert_eq!(
            SdpMessage::Offer {
                from: id_a(),
                to: None,
                room_id: "r3".into(),
                sdp: String::new()
            }
            .room_id(),
            Some("r3")
        );
        assert_eq!(
            SdpMessage::Ready {
                room_id: "r4".into(),
                initiator: false,
                peers: vec![],
                display_names: HashMap::new(),
                protocol: 0,
            }
            .room_id(),
            Some("r4")
        );
        assert_eq!(
            SdpMessage::Error {
                code: 0,
                message: String::new()
            }
            .room_id(),
            None
        );
        assert_eq!(
            SdpMessage::ScreenShareStarted {
                from: id_a(),
                room_id: "r5".into(),
                track_id: 1
            }
            .room_id(),
            Some("r5")
        );
        assert_eq!(
            SdpMessage::RequestRenegotiation {
                room_id: "r6".into(),
                needed_slots: 2
            }
            .room_id(),
            Some("r6")
        );
    }

    #[test]
    fn test_screen_share_started_message_serde() {
        let msg = SdpMessage::ScreenShareStarted {
            from: id_a(),
            room_id: "r1".into(),
            track_id: 42,
        };
        let json = serde_json::to_string(&msg).expect("ser");
        assert!(json.contains("\"type\":\"screen_share_started\""));
        let back: SdpMessage = serde_json::from_str(&json).expect("de");
        assert_eq!(back, msg);

        let msg2 = SdpMessage::ScreenShareStopped {
            from: id_a(),
            room_id: "r1".into(),
            track_id: 42,
        };
        let json2 = serde_json::to_string(&msg2).expect("ser");
        let back2: SdpMessage = serde_json::from_str(&json2).expect("de");
        assert_eq!(back2, msg2);
    }

    #[test]
    fn test_mute_audio_serde() {
        let msg = SdpMessage::MuteAudio {
            from: id_a(),
            room_id: "r1".into(),
        };
        let json = serde_json::to_string(&msg).expect("ser");
        assert!(json.contains("\"type\":\"mute_audio\""));
        let back: SdpMessage = serde_json::from_str(&json).expect("de");
        assert_eq!(back, msg);
        assert_eq!(msg.room_id(), Some("r1"));

        let msg2 = SdpMessage::UnmuteAudio {
            from: id_a(),
            room_id: "r1".into(),
        };
        let json2 = serde_json::to_string(&msg2).expect("ser");
        assert!(json2.contains("\"type\":\"unmute_audio\""));
        let back2: SdpMessage = serde_json::from_str(&json2).expect("de");
        assert_eq!(back2, msg2);
        assert_eq!(msg2.room_id(), Some("r1"));
    }

    #[test]
    fn test_room_status_serde() {
        let msg = SdpMessage::RoomStatus {
            room_id: "r1".into(),
            participants: vec![
                ParticipantStatus {
                    id: id_a(),
                    display_name: Some("Alice".into()),
                    audio_muted: true,
                    video_muted: false,
                    screen_sharing: false,
                    e2ee: false,
                    role: Role::Host,
                },
                ParticipantStatus {
                    id: id_b(),
                    display_name: None,
                    audio_muted: false,
                    video_muted: true,
                    screen_sharing: true,
                    e2ee: true,
                    role: Role::Member,
                },
            ],
            e2ee_required: false,
            apps: Vec::new(),
            recording: None,
        };
        let json = serde_json::to_string(&msg).expect("ser");
        assert!(json.contains("\"type\":\"room_status\""));
        assert!(json.contains("\"audio_muted\":true"));
        let back: SdpMessage = serde_json::from_str(&json).expect("de");
        assert_eq!(back, msg);
        assert_eq!(msg.room_id(), Some("r1"));
    }

    fn app_status() -> AppStatus {
        AppStatus {
            id: id_a(),
            name: "Recorder".into(),
            purpose: "Transcript".into(),
        }
    }

    #[test]
    fn app_attached_wire_shape() {
        let msg = SdpMessage::AppAttached {
            room_id: "r".into(),
            app: app_status(),
        };
        let json = serde_json::to_string(&msg).expect("ser");
        assert_eq!(
            json,
            r#"{"type":"app_attached","room_id":"r","app":{"id":"00000000-0000-0000-0000-000000000000","name":"Recorder","purpose":"Transcript"}}"#
        );
        let back: SdpMessage = serde_json::from_str(&json).expect("de");
        assert_eq!(back, msg);
    }

    #[test]
    fn app_detached_wire_shape() {
        let msg = SdpMessage::AppDetached {
            room_id: "r".into(),
            app_id: id_a(),
        };
        let json = serde_json::to_string(&msg).expect("ser");
        assert_eq!(
            json,
            r#"{"type":"app_detached","room_id":"r","app_id":"00000000-0000-0000-0000-000000000000"}"#
        );
        let back: SdpMessage = serde_json::from_str(&json).expect("de");
        assert_eq!(back, msg);
    }

    #[test]
    fn app_messages_have_no_sender() {
        let attached = SdpMessage::AppAttached {
            room_id: "r".into(),
            app: app_status(),
        };
        let detached = SdpMessage::AppDetached {
            room_id: "r".into(),
            app_id: id_a(),
        };
        for (msg, kind) in [(attached, "app_attached"), (detached, "app_detached")] {
            assert_eq!(msg.sender(), None);
            assert_eq!(msg.target(), None);
            assert_eq!(msg.kind(), kind);
            assert_eq!(msg.room_id(), Some("r"));
        }
    }

    #[test]
    fn room_status_without_apps() {
        let json = r#"{"type":"room_status","room_id":"r","participants":[]}"#;
        let SdpMessage::RoomStatus { apps, .. } = serde_json::from_str(json).expect("de") else {
            panic!("expected room_status");
        };
        assert!(apps.is_empty());
        let msg = SdpMessage::RoomStatus {
            room_id: "r".into(),
            participants: Vec::new(),
            e2ee_required: false,
            apps,
            recording: None,
        };
        let out = serde_json::to_string(&msg).expect("ser");
        assert!(!out.contains("apps"));
    }

    #[test]
    fn start_recording_wire_shape() {
        let json = r#"{"type":"start_recording","from":"00000000-0000-0000-0000-000000000000","room_id":"r"}"#;
        let msg: SdpMessage = serde_json::from_str(json).expect("de");
        assert_eq!(serde_json::to_string(&msg).expect("ser"), json);
        assert_eq!(msg.sender(), Some(id_a()));
        assert_eq!(msg.kind(), "start_recording");
        assert_eq!(msg.room_id(), Some("r"));
    }

    #[test]
    fn stop_recording_wire_shape() {
        let json = r#"{"type":"stop_recording","from":"00000000-0000-0000-0000-000000000000","room_id":"r"}"#;
        let msg: SdpMessage = serde_json::from_str(json).expect("de");
        assert_eq!(serde_json::to_string(&msg).expect("ser"), json);
        assert_eq!(msg.sender(), Some(id_a()));
        assert_eq!(msg.kind(), "stop_recording");
    }

    #[test]
    fn recording_started_wire_shape() {
        let json = r#"{"type":"recording_started","room_id":"r","recording":{"recording_id":"00000000-0000-0000-0000-000000000001","elapsed_ms":42}}"#;
        let msg: SdpMessage = serde_json::from_str(json).expect("de");
        assert_eq!(serde_json::to_string(&msg).expect("ser"), json);
        assert_eq!(msg.sender(), None);
        assert_eq!(msg.kind(), "recording_started");
        assert_eq!(msg.room_id(), Some("r"));
    }

    #[test]
    fn recording_stopped_wire_shape() {
        let json = r#"{"type":"recording_stopped","room_id":"r","recording_id":"00000000-0000-0000-0000-000000000001","reason":"room_closed"}"#;
        let msg: SdpMessage = serde_json::from_str(json).expect("de");
        assert_eq!(serde_json::to_string(&msg).expect("ser"), json);
        let SdpMessage::RecordingStopped {
            recording_id,
            reason,
            ..
        } = &msg
        else {
            panic!("expected recording_stopped");
        };
        assert_eq!(
            recording_id.to_string(),
            "00000000-0000-0000-0000-000000000001"
        );
        assert_eq!(*reason, RecordingStopReason::RoomClosed);
        assert_eq!(msg.sender(), None);
        assert_eq!(msg.kind(), "recording_stopped");
        assert_eq!(msg.room_id(), Some("r"));
    }

    #[test]
    fn room_status_without_recording_omits_it() {
        let msg = SdpMessage::RoomStatus {
            room_id: "r".into(),
            participants: Vec::new(),
            e2ee_required: false,
            apps: Vec::new(),
            recording: None,
        };
        let out = serde_json::to_string(&msg).expect("ser");
        assert!(!out.contains("recording"));
        let json = r#"{"type":"room_status","room_id":"r","participants":[]}"#;
        let SdpMessage::RoomStatus { recording, .. } = serde_json::from_str(json).expect("de")
        else {
            panic!("expected room_status");
        };
        assert_eq!(recording, None);
    }

    #[test]
    fn test_video_config_changed_serde() {
        let msg = SdpMessage::VideoConfigChanged {
            from: id_a(),
            room_id: "r1".into(),
            width: 1920,
            height: 1080,
            fps: 30,
        };
        let json = serde_json::to_string(&msg).expect("ser");
        assert!(json.contains("\"type\":\"video_config_changed\""));
        assert!(json.contains("\"width\":1920"));
        assert!(json.contains("\"height\":1080"));
        assert!(json.contains("\"fps\":30"));
        let back: SdpMessage = serde_json::from_str(&json).expect("de");
        assert_eq!(back, msg);
        assert_eq!(msg.room_id(), Some("r1"));
    }

    #[test]
    fn test_e2ee_public_key_serde() {
        let msg = SdpMessage::E2eePublicKey {
            from: id_a(),
            room_id: "r1".into(),
            public_key: "base64pubkey==".into(),
            identity_key: None,
            signature: None,
        };
        let json = serde_json::to_string(&msg).expect("ser");
        assert!(json.contains("\"type\":\"e2ee_public_key\""));
        assert!(json.contains("\"public_key\":\"base64pubkey==\""));
        let back: SdpMessage = serde_json::from_str(&json).expect("de");
        assert_eq!(back, msg);
        assert_eq!(msg.room_id(), Some("r1"));
    }

    #[test]
    fn test_e2ee_sender_key_serde() {
        let msg = SdpMessage::E2eeSenderKey {
            from: id_a(),
            to: id_b(),
            room_id: "r1".into(),
            encrypted_key: "encrypteddata==".into(),
            key_id: 42,
        };
        let json = serde_json::to_string(&msg).expect("ser");
        assert!(json.contains("\"type\":\"e2ee_sender_key\""));
        assert!(json.contains("\"key_id\":42"));
        let back: SdpMessage = serde_json::from_str(&json).expect("de");
        assert_eq!(back, msg);
        assert_eq!(msg.room_id(), Some("r1"));
    }

    #[test]
    fn test_request_keyframe_serde() {
        let msg = SdpMessage::RequestKeyframe {
            from: id_a(),
            target: id_b(),
            room_id: "r1".into(),
        };
        let json = serde_json::to_string(&msg).expect("ser");
        assert!(json.contains("\"type\":\"request_keyframe\""));
        let back: SdpMessage = serde_json::from_str(&json).expect("de");
        assert_eq!(back, msg);
        assert_eq!(msg.room_id(), Some("r1"));
        assert_eq!(msg.kind(), "request_keyframe");
    }

    #[test]
    fn test_video_subscription_serde() {
        let msg = SdpMessage::VideoSubscription {
            from: id_a(),
            room_id: "r1".into(),
            paused: vec![id_b()],
        };
        let json = serde_json::to_string(&msg).expect("ser");
        assert!(json.contains("\"type\":\"video_subscription\""));
        assert!(json.contains("\"paused\":["));
        let back: SdpMessage = serde_json::from_str(&json).expect("de");
        assert_eq!(back, msg);
        assert_eq!(msg.room_id(), Some("r1"));
        assert_eq!(msg.kind(), "video_subscription");
        assert_eq!(msg.sender(), Some(id_a()));
        assert_eq!(msg.target(), None);
    }

    #[test]
    fn test_e2ee_key_rotation_serde() {
        let msg = SdpMessage::E2eeKeyRotation {
            from: id_a(),
            room_id: "r1".into(),
            key_id: 7,
        };
        let json = serde_json::to_string(&msg).expect("ser");
        assert!(json.contains("\"type\":\"e2ee_key_rotation\""));
        assert!(json.contains("\"key_id\":7"));
        let back: SdpMessage = serde_json::from_str(&json).expect("de");
        assert_eq!(back, msg);
        assert_eq!(msg.room_id(), Some("r1"));
    }

    #[test]
    fn test_screen_share_routed_serde() {
        let msg = SdpMessage::ScreenShareRouted {
            from: id_a(),
            mid: "5".into(),
            room_id: "room-1".into(),
        };
        let json = serde_json::to_string(&msg).unwrap();
        assert!(json.contains("\"type\":\"screen_share_routed\""));
        assert!(json.contains("\"mid\":\"5\""));
        let back: SdpMessage = serde_json::from_str(&json).unwrap();
        assert_eq!(back.kind(), "screen_share_routed");
        assert_eq!(back.room_id(), Some("room-1"));
        assert_eq!(back, msg);
    }

    #[test]
    fn participant_status_without_role_is_member() {
        let json = format!(
            r#"{{"type":"room_status","room_id":"r1","participants":[{{"id":"{}","audio_muted":false,"video_muted":false,"screen_sharing":false}}]}}"#,
            id_a()
        );
        let SdpMessage::RoomStatus { participants, .. } =
            serde_json::from_str::<SdpMessage>(&json).expect("de")
        else {
            panic!("expected room_status");
        };
        assert_eq!(participants[0].role, Role::Member);

        let host = ParticipantStatus {
            id: id_a(),
            display_name: None,
            audio_muted: false,
            video_muted: false,
            screen_sharing: false,
            e2ee: false,
            role: Role::Host,
        };
        let json = serde_json::to_string(&host).expect("ser");
        assert!(json.contains("\"role\":\"host\""));
    }
}
