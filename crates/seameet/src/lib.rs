//! # seameet
//!
//! A WebRTC SFU on [str0m](https://docs.rs/str0m) and tokio: WebSocket
//! signaling, room membership, media forwarding and end-to-end encryption
//! support for browser participants.
//!
//! ## Quick start
//!
//! `SeaMeetServer` (feature `sfu`) is the entry point. It binds the
//! WebSocket signaling listener and the UDP media socket, then runs until the
//! listener closes.
//!
//! ```rust,no_run
//! # #[cfg(feature = "sfu")]
//! # async fn run() -> Result<(), seameet::SeaMeetError> {
//! use seameet::{Admission, SeaMeetServer};
//!
//! let server = SeaMeetServer::builder()
//!     .ws_addr("0.0.0.0:3001")
//!     .udp_port(10000)
//!     .host_ip("192.0.2.10".parse().expect("ip"))
//!     .on_authenticate(|req| async move {
//!         match req.token.as_deref() {
//!             Some("secret") => Ok(Admission::anonymous()),
//!             _ => Err("invalid token".to_owned()),
//!         }
//!     })
//!     .build()
//!     .await?;
//! server.run().await?;
//! # Ok(())
//! # }
//! ```
//!
//! ## Features
//!
//! - `tungstenite` (default): WebSocket signaling transport.
//! - `sfu`: `SeaMeetServer` and the signaling engine. Without `tungstenite` it has no WebSocket listener: embed it through `connection_handler()`.
//! - `system-apps`: in-process apps attached to a room. Implies `sfu`.
//! - `recording`: per-speaker room recording. Implies `system-apps`.
//!
//! ### Unstable features
//!
//! - `room`: experimental in-process `Room` API with its `pipeline` and `rtp`
//!   modules. It does not carry media to remote browsers yet.
//! - `opus-ffi`: native Opus codec through FFI for the `room` API.
//!
//! What these two features expose is hidden from this documentation and is
//! not covered by semantic versioning: it can change or be removed in any
//! release, including a patch release.

#![warn(missing_docs)]

#[cfg(feature = "system-apps")]
pub mod apps;
#[cfg(feature = "room")]
mod codec;
mod domain;
#[cfg(feature = "room")]
#[doc(hidden)]
pub mod pipeline;
#[cfg(feature = "recording")]
pub mod recording;
#[cfg(feature = "room")]
mod room;
#[cfg(feature = "room")]
#[doc(hidden)]
pub mod rtp;
mod signaling;

#[cfg(feature = "sfu")]
mod server;
#[cfg(feature = "sfu")]
mod server_event;
#[cfg(feature = "sfu")]
mod server_stats;
#[cfg(feature = "sfu")]
mod sfu;

// ── Ids, errors, events ─────────────────────────────────────────────────

pub use crate::domain::{Admission, ParticipantId, RecordingId, Role, SeaMeetError};
#[cfg(feature = "system-apps")]
pub use crate::domain::{AppSpec, InvalidAppSpec};
pub use uuid::Uuid;

// ── Wire protocol ───────────────────────────────────────────────────────

pub use crate::signaling::message::{
    AppStatus, ParticipantStatus, RecordingStopReason, RoomRecording,
};
pub use crate::signaling::SdpMessage;

// ── Transport, for connections accepted by the host ─────────────────────

#[cfg(feature = "sfu")]
pub use crate::signaling::transport::{
    Close, CloseListener, ConnectionContext, ConnectionReader, IncomingConnection, WsSink,
    OUTBOUND_QUEUE_CAP,
};
#[cfg(all(feature = "sfu", feature = "tungstenite"))]
pub use crate::signaling::ws_listener::DEFAULT_MAX_MESSAGE_SIZE;

// ── WebSocket client ────────────────────────────────────────────────────

pub use crate::signaling::SignalingBackend;
#[cfg(feature = "tungstenite")]
pub use crate::signaling::{WsSignaling, WsSignalingConfig};

// ── Server ──────────────────────────────────────────────────────────────

#[cfg(feature = "sfu")]
pub use crate::signaling::engine::{RateLimit, PROTOCOL_VERSION};
#[cfg(feature = "system-apps")]
pub use apps::{
    AttachError, AttachedApp, Fingerprint, FrameDecryptor, FrameError, KeyError, SystemApps,
    SystemIdentityKey,
};
#[cfg(feature = "recording")]
pub use recording::{
    FinalizeError, FsSink, Manifest, ObjectKey, RecordingError, RecordingSink, Recordings,
    SinkError,
};
#[cfg(feature = "sfu")]
pub use server::{
    AuthRequest, ConnectionHandler, RoomControl, RoomInfo, SeaMeetServer, SeaMeetServerBuilder,
    ShutdownHandle, StatsHandle,
};
#[cfg(feature = "sfu")]
pub use server_event::ServerEvent;
#[cfg(feature = "sfu")]
pub use server_stats::ServerStats;

// ── Unstable in-process Room (feature `room`), outside the semver contract ──

#[cfg(feature = "room")]
#[doc(hidden)]
pub use crate::codec::{
    AudioPassthrough, OpusDecoder, OpusEncoder, OpusEncoderConfig, Vp8Decoder, Vp8Encoder,
    Vp8EncoderConfig,
};
#[cfg(feature = "room")]
#[doc(hidden)]
pub use crate::domain::RoomEvent;
#[cfg(feature = "room")]
#[doc(hidden)]
pub use crate::domain::{
    AudioSource, Decoder, EncodedAudio, EncodedVideo, Encoder, Passthrough, PcmFrame, Processor,
    ProcessorHint, TrackDirection, TrackHandle, TrackId, VideoFrame, VideoSource, VideoTrackKind,
};
#[cfg(feature = "room")]
#[doc(hidden)]
pub use room::{Room, RoomConfig, RoomHandle};
