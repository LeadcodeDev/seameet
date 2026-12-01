//! # seameet
//!
//! Real-time audio/video peer for WebRTC.
//! Rust receives, processes, and re-emits media between browser participants.
//!
//! ## Quick start
//!
//! ```rust,no_run
//! use seameet::{Room, RoomConfig, RoomEvent, Passthrough, WsSignaling, ParticipantId};
//! use tokio_stream::StreamExt;
//!
//! #[tokio::main]
//! async fn main() -> Result<(), seameet::SeaMeetError> {
//!     let room = Room::new(RoomConfig::default());
//!     let mut events = room.events();
//!
//!     // Connect participant A
//!     let signaling_a = WsSignaling::connect("ws://localhost:8080").await?;
//!     let handle_a = room.add_participant(
//!         ParticipantId::random(),
//!         signaling_a,
//!         Passthrough,
//!     ).await?;
//!
//!     // Listen to room events
//!     while let Some(event) = events.next().await {
//!         match event {
//!             RoomEvent::RoomEnded { .. } => break,
//!             RoomEvent::SpeechStarted { participant } => {
//!                 println!("{participant} started speaking");
//!             }
//!             _ => {}
//!         }
//!     }
//!     Ok(())
//! }
//! ```
//!
//! ## Participant management
//!
//! ```rust,no_run
//! # use seameet::{Room, RoomConfig, ParticipantId, SeaMeetError};
//! # fn example(room: &Room, id_a: &ParticipantId) -> Result<(), SeaMeetError> {
//! // Check if a participant is present
//! if room.has_participant(id_a) {
//!     let handle = room.get_participant(id_a)?;
//! }
//!
//! // List all participants
//! let handles = room.fetch_participants();
//! println!("{} participant(s) connected", handles.len());
//! # Ok(())
//! # }
//! ```

pub mod codec;
pub mod domain;
pub mod pipeline;
pub mod room;
pub mod rtp;
pub mod signaling;

#[cfg(feature = "sfu")]
pub mod sfu;

// ── Core types ──────────────────────────────────────────────────────────

pub use crate::domain::{
    EncodedAudio, EncodedVideo, ParticipantId, PcmFrame, RoomEvent, SeaMeetError, TrackDirection,
    TrackHandle, TrackId, VideoFrame, VideoTrackKind,
};
pub use uuid::Uuid;

// ── Traits ──────────────────────────────────────────────────────────────

pub use crate::domain::{AudioSource, Decoder, Encoder, Processor, ProcessorHint, VideoSource};

// ── Codec implementations ───────────────────────────────────────────────

pub use crate::codec::{
    AudioPassthrough, OpusDecoder, OpusEncoder, OpusEncoderConfig, Vp8Decoder, Vp8Encoder,
    Vp8EncoderConfig,
};
pub use crate::domain::Passthrough;

// ── Signaling ───────────────────────────────────────────────────────────

pub use crate::signaling::engine::{
    dispatch as signaling_dispatch, run_connection, NoopHooks, SignalingHooks, SignalingState,
    Room as SignalingRoom, Member, WsSink,
};
pub use crate::signaling::transport::{ConnectionReader, IncomingConnection, TransportListener};
pub use crate::signaling::{SdpMessage, SignalingBackend};

#[cfg(feature = "tungstenite")]
pub use crate::signaling::{WsSignaling, WsSignalingConfig};
#[cfg(feature = "tungstenite")]
pub use crate::signaling::ws_listener::WsListener;

// ── Pipeline (low-level escape hatch) ───────────────────────────────────

pub use crate::pipeline::{
    InboundPipeline, MediaKind, Mid, OutboundPipeline, PeerCmd, PeerConnection, PeerEvent,
    ProcessorChain,
};

// ── SFU ───────────────────────────────────────────────────────────────

#[cfg(feature = "sfu")]
pub mod server;
#[cfg(feature = "sfu")]
pub mod server_event;

#[cfg(feature = "sfu")]
pub use server::SeaMeetServer;
#[cfg(feature = "sfu")]
pub use server_event::ServerEvent;

// ── High-level facade ───────────────────────────────────────────────────

pub use room::{Room, RoomConfig, RoomHandle};
