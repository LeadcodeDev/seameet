//! Per-speaker room recording.

mod fs;
#[allow(dead_code)]
mod key;
#[allow(dead_code)]
mod sink;
#[cfg(test)]
#[allow(dead_code)]
mod testing;

#[allow(dead_code)]
mod opus;

pub use fs::{FsSink, FsWriter};
pub use key::ObjectKey;
pub use sink::{RecordingSink, SinkError, SinkWriter};
