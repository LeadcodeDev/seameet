//! Core types and traits for the SeaMeet real-time communication framework.

pub mod admission;
#[cfg(feature = "system-apps")]
pub mod app;
pub mod error;
#[cfg(feature = "room")]
pub mod events;
#[cfg(feature = "room")]
pub mod frame;
pub mod participant;
pub mod recording;
#[cfg(feature = "room")]
pub mod track;
#[cfg(feature = "room")]
pub mod traits;

pub use admission::{Admission, Role};
#[cfg(feature = "system-apps")]
pub use app::{AppSpec, InvalidAppSpec};
pub use error::SeaMeetError;
#[cfg(feature = "room")]
pub use events::RoomEvent;
#[cfg(feature = "room")]
pub use frame::{EncodedAudio, EncodedVideo, PcmFrame, VideoFrame};
pub use participant::ParticipantId;
pub use recording::RecordingId;
#[cfg(feature = "room")]
pub use track::{TrackDirection, TrackHandle, TrackId, VideoTrackKind};
#[cfg(feature = "room")]
pub use traits::{
    AudioSource, Decoder, Encoder, Passthrough, Processor, ProcessorHint, VideoSource,
};
