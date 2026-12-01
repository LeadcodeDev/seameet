#![cfg(feature = "recording")]

#[path = "common/sink_contract.rs"]
mod sink_contract;

use bytes::Bytes;
use seameet::recording::{FsSink, ObjectKey, RecordingSink, SinkWriter};

#[tokio::test]
async fn fs_sink_honours_the_contract() {
    let dir = tempfile::TempDir::new().unwrap();
    let sink = FsSink::new(dir.path());
    sink_contract::contract(&sink, "contract").await;
}

#[tokio::test]
async fn fs_writer_is_invisible_until_finish() {
    let dir = tempfile::TempDir::new().unwrap();
    let sink = FsSink::new(dir.path());
    let key = ObjectKey::new("room/track.opus").unwrap();
    let dest = dir.path().join("room/track.opus");

    let mut writer = sink.create(&key).await.unwrap();
    writer.write(Bytes::from_static(b"data")).await.unwrap();
    assert!(!dest.exists());
    writer.finish().await.unwrap();
    assert!(dest.exists());
}
