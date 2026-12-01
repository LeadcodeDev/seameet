//! Per-speaker room recording.

#[allow(dead_code)]
mod finalize;
mod fs;
#[allow(dead_code)]
mod ingest;
#[allow(dead_code)]
mod key;
#[allow(dead_code)]
mod sink;
#[cfg(test)]
#[allow(dead_code)]
mod testing;

#[allow(dead_code)]
mod manifest;

#[allow(dead_code)]
mod opus;

pub use fs::{FsSink, FsWriter};
pub use key::ObjectKey;
pub use manifest::{
    Chunk, Event, EventKind, Manifest, ManifestStatus, Presence, RecorderInfo, Segment, Track,
    TrackStatus,
};
pub use sink::{RecordingSink, SinkError, SinkWriter};
