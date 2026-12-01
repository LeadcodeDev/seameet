# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project
adheres to [Semantic Versioning](https://semver.org/).

## [Unreleased]

### Added

- System identities (`SystemApps::attach`, feature `system-apps`): in-process
  room apps that receive E2EE sender keys and decrypt media frames;
  `room_status.apps`, `app_attached`, `app_detached`.
- Per-participant audio recording (feature `recording`):
  `SeaMeetServerBuilder::recording_sink`,
  `SeaMeetServer::{start,stop,finalize}_recording`, the `RecordingSink`
  storage trait and its `FsSink` adapter, host-only
  `start_recording`/`stop_recording`, `recording_started`/`recording_stopped`,
  `room_status.recording`, and `ServerEvent::RecordingStarted`,
  `RecordingFinished` and `RecordingFailed`.
- S3-compatible recording storage (feature `recording-s3`, implies
  `recording`): `S3Sink` and `S3SinkConfig`.

### Breaking

- `on_authenticate` returns `Admission` (identity, display name, role)
  instead of `Option<ParticipantId>`.
- `Member::with_display_name` is replaced by `Member::new(.., role)`,
  `SignalingState::join` and `dispatch` take a `Role`, and
  `ParticipantStatus` gains a `role` field.
- `SdpMessage::RoomStatus` gains an `apps` field.
- `SdpMessage::RoomStatus` gains a `recording` field.

### Changed

- seameet is published as a single crate. The former `seameet-core`,
  `-signaling`, `-rtp`, `-codec`, `-pipeline` and `-sfu` crates are modules,
  and the optional parts are the `tungstenite`, `sfu`, `room` and
  `opus-ffi` features.

### Removed

- The `vp8-ffi` feature. Its encoder and decoder returned "not yet
  implemented", and its `vpx` 0.3 dependency needs nightly Rust and pulls a
  build dependency with a security advisory.
- A connection joins exactly one room. Sender, room and addressee of every
  message are taken from the connection.
- `WsSink` is a bounded queue; a full queue closes the connection.

### Security

- Signaling bounds message size, outbound queues, open connections, chat
  content and messages sent before `join`.
- The SFU only binds a UDP source to the participant whose `Rtc` accepts it.
