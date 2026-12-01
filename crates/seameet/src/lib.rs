//! # seameet
//!
//! A WebRTC SFU on [str0m](https://docs.rs/str0m) and tokio: WebSocket
//! signaling, room membership, media forwarding and end-to-end encryption
//! support for browser participants.
//!
//! ## Quick start
//!
//! [`SeaMeetServer`] (feature `sfu`) is the entry point. It binds the
//! WebSocket signaling listener and the UDP media socket, then runs until the
//! listener closes.
//!
//! ```rust,no_run
//! # #[cfg(feature = "sfu")]
//! # async fn run() -> Result<(), seameet::SeaMeetError> {
//! use seameet::SeaMeetServer;
//!
//! let server = SeaMeetServer::builder()
//!     .ws_addr("0.0.0.0:3001")
//!     .udp_port(10000)
//!     .on_authenticate(|_pid, _room, token| async move {
//!         match token {
//!             Some(t) if t == "secret" => Ok(()),
//!             _ => Err("invalid token".to_owned()),
//!         }
//!     })
//!     .build()
//!     .await?;
//! server.run().await;
//! # Ok(())
//! # }
//! ```
//!
//! ## Features
//!
//! - `tungstenite` (default): WebSocket signaling transport.
//! - `sfu`: [`SeaMeetServer`] and the `sfu` module. Implies `tungstenite`.
//! - `opus-ffi`, `vp8-ffi`: native codecs through FFI.
//! - `room`: experimental in-process `Room` API. It does not carry media to
//!   remote browsers yet.

pub mod codec;
pub mod domain;
#[cfg(feature = "room")]
pub mod pipeline;
#[cfg(feature = "room")]
pub mod room;
#[cfg(feature = "room")]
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

#[cfg(feature = "room")]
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
pub use server::{ConnectionHandler, SeaMeetServer, ShutdownHandle};
#[cfg(feature = "sfu")]
pub use server_event::ServerEvent;

// ── High-level facade ───────────────────────────────────────────────────

#[cfg(feature = "room")]
pub use room::{Room, RoomConfig, RoomHandle};
