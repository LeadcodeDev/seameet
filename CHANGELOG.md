# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project
adheres to [Semantic Versioning](https://semver.org/).

## [Unreleased]

### Added

- `vendored-openssl` feature (default): str0m's OpenSSL is compiled from
  source as before; without it the system OpenSSL is linked. The README
  lists the build requirements of each.
- `video_subscription` signaling message: a receiver lists the sources whose
  camera video it does not want; the SFU stops forwarding it, keeps the slot,
  and asks the source for a keyframe when the source is resumed.
- `ServerStats::datagrams_dropped`: datagrams dropped because a
  participant's media task already had 1,024 waiting.
- `SeaMeetServer::stats_handle()` returns a `StatsHandle` that reads the
  counters while the server runs.
- `ConnectionContext` on `IncomingConnection`: the client address (filled
  by the listener) and an optional `Admission` for a connection the host
  already authenticated, which then skips `on_authenticate`.
- `examples/axum.rs`: embedding in an axum 0.8 server, with the size limit,
  ping, idle timeout and close protocol of the built-in listener.
- `OUTBOUND_QUEUE_CAP` and `DEFAULT_MAX_MESSAGE_SIZE` are exported for
  adapters.
- `SeaMeetServerBuilder::max_rooms` and `SignalingState::set_max_rooms`: a
  join that would create a room beyond the cap is refused with error 503.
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

- Recording recovery: `Recordings::recover` and a pass at the start of
  `run_until` finalise recordings an earlier process left unfinished,
  including the chunks its last manifest did not list.
- Manifest: `Track::undecryptable` (intervals lost to a missing sender key),
  `TrackStatus::Dropped` and `Manifest::tracks_capped`.
- `SeaMeetServerBuilder::recording_shutdown_grace` (30 s by default), apart
  from `shutdown_grace`, and `ShutdownHandle::is_shutdown`.
- `SeaMeetServerBuilder::rate_check_timeout` (1 s by default).
- `SeaMeetServer::message_events`, a separate queue for
  `ServerEvent::MessageReceived`.
- `WsSink::channel_with_close`, `Close` and `CloseListener`: the server ends
  a connection with its final error and a close frame (`4000 + status`).
- `ServerStats::packets_unrouted` and `ServerStats::route_refusals`.
- `SeaMeetError::Config` and `SeaMeetError::Media`.
- `FrameDecryptor::request_key` and `FrameDecryptor::install_pending_keys`.

### Breaking

- `SdpMessage::Join` gains `protocol: Option<u32>` and `SdpMessage::Ready`
  gains `protocol: u32` (`PROTOCOL_VERSION`, 1). A `join` that names another
  version is refused with error 426; one without the field is taken as 1.
- Recording: finalisation fails with `FinalizeError::MissingChunk` when a chunk
  the manifest lists is gone, instead of filling it with silence; the chunks
  are kept and the manifest stays retryable. `Manifest` has a new `lease`
  field and `FinalizeError` new variants `Leased` and `MissingChunk`.
- `SeaMeetServerBuilder::on_authenticate` takes a closure of `AuthRequest`
  (room, token, client address) instead of `(room, token)`, and
  `SignalingHooks::on_authenticate` gains a `&ConnectionContext`.
- `sfu` no longer implies `tungstenite`. Without it there is no built-in
  listener; embed the server with `connection_handler()`.
- `#[non_exhaustive]` on `Manifest` and its related types, `ParticipantStatus`,
  `Admission`, `S3SinkConfig`, `IncomingConnection` and `WsSignalingConfig`,
  so a later field is not a breaking change. Build them with
  `S3SinkConfig::new`, `IncomingConnection::new`, `Admission::anonymous` or
  `identified`, and `WsSignalingConfig::default`, then set fields.
- `RecordingSink::list_prefixes`, `list`, `delete` and `delete_prefix` have
  default implementations returning the new `SinkError::Unsupported`.
- `ServerEvent::AuthRejected` and `RateLimited` are sent on
  `SeaMeetServer::rejection_events()` instead of `events()`, so refused
  joins cannot push lifecycle and recording events out of a slow subscriber.
- The listener accepts at most 128 connections per IP address by default
  (`max_connections_per_ip`, `None` removes the cap).
- Bandwidth estimation is off unless `bwe_kbps` is set, so `bwe_update` is
  no longer sent by default. With it on at the former default of 8,000
  kbit/s, str0m paced video at 8.8 Mbit/s per receiver and video fell up to
  1.7 s behind audio above that rate.
- `ws_listener::MAX_MESSAGE_SIZE` (64 KiB) is replaced by
  `DEFAULT_MAX_MESSAGE_SIZE` (256 KiB), set with
  `SeaMeetServerBuilder::max_message_size` or
  `WsListener::with_max_message_size`. An offer for a room of 11 or more
  exceeded the old limit.
- `SeaMeetServerBuilder::build` fails with `SeaMeetError::Config` when no
  address a remote client can reach is set (`host_ip`, `public_ip` or a
  specific `udp_bind_ip`). `local_only()` accepts the `127.0.0.1` candidate
  for local development.
- `SeaMeetServer::run` and `run_until` return `Result<(), SeaMeetError>`:
  `Err(SeaMeetError::Media)` when the UDP reader task ended and the server
  stopped itself.
- `ServerEvent::MessageReceived` is no longer sent on `events()`; subscribe to
  `message_events()`.
- `RecordingSink` gains two required methods, `list` and `delete`.
- `SeaMeetServerBuilder::build` returns `SeaMeetError::Config` for a zero
  `event_capacity`, `max_room_members`, `max_room_id_len`, `max_connections`,
  `auth_timeout`, `rate_check_timeout` or rate-limit burst, and
  `max_chat_history(0)` now keeps no history.
- `on_authenticate` returns `Admission` (identity, display name, role)
  instead of `Option<ParticipantId>`.
- `Member::with_display_name` is replaced by `Member::new(.., role)`,
  `SignalingState::join` and `dispatch` take a `Role`, and
  `ParticipantStatus` gains a `role` field.
- `SdpMessage::RoomStatus` gains an `apps` field.
- `SdpMessage::RoomStatus` gains a `recording` field.

### Changed

- `room_status` is coalesced per room over 50 ms: a burst of changes sends
  one snapshot with the final state. A joiner now gets its chat history
  before its first `room_status`.
- Raw packet events are no longer enabled on each participant's `Rtc`; they
  only fed a log line.
- seameet is published as a single crate. The former `seameet-core`,
  `-signaling`, `-rtp`, `-codec`, `-pipeline` and `-sfu` crates are modules,
  and the optional parts are the `tungstenite`, `sfu`, `room` and
  `opus-ffi` features.

- `ServerEvent::PeerConnected` and `RoomCreated` are sent after the join is
  admitted; a refused join emits neither them nor `PeerDisconnected`.
- The `room` and `opus-ffi` features are marked unstable and their items are
  hidden from the generated documentation.
- Finalisation deletes only the chunks it folded into the final files, and a
  finalisation that fails at stop stores the complete manifest as `failed`.
- The example server refuses to start without an authentication mode
  (`SEAMEET_ALLOW_UNAUTHENTICATED=true` for the open mode), grants the host
  role through `SEAMEET_HOST_TOKEN`, and its web client asks before sending
  E2EE keys to a server app and blocks a peer whose identity key changed.

### Fixed

- Recording: two server processes sharing one sink no longer finalise the
  same recording. A recorder or finaliser writes a lease (`Manifest::lease`,
  renewed every 30 s) that recovery and finalisation respect until it
  expires. Without conditional writes, two processes that read an expired
  lease at the same moment can still both take it.
- A video packet dropped at a receiver's full queue now requests a keyframe
  from its source, at most once per second per receiver and source.
- A persistent `accept` error (such as `EMFILE`) pauses the listener for
  100 ms instead of spinning, and repeated UDP `recv_from` errors pause the
  media reader for 50 ms and log once.
- A message over the size limit gets error 413 and close code 1009 instead
  of a close that looked normal.
- A connection task that is cancelled or panics removes its member.
- A slow `on_rate_check` or `on_authenticate` hook no longer hides a
  shutdown or a kick from the connection.
- A join from a connection superseded while it waited is refused.
- The recording controller task ends after shutdown.
- A track that sends oversized or too many bytes is dropped from the
  recording instead of failing it for the room.
- The recorder reports a sender key it missed, asks for it again and lists
  the lost interval.
- A media session closed by the transport is reported to the client with the
  503 `media session ended` error.
- A source without a free slot at a receiver triggers a renegotiation
  request; two joins close together no longer leave one of them without
  media.
- `RtcpPacket::from_bytes` returns an error for a length field shorter than
  the packet type.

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
- STUN from an unknown source is rate limited before any lookup, and a
  participant holds at most 16 UDP routes.
- E2EE key messages and state notices are relayed from their parsed fields,
  and key material longer than 256 bytes is refused.
- The forwarding path logs a missing slot or stream on state change instead
  of once per packet.
- The 8 KiB chat limit applies to the content once escaped as JSON, so a
  message of control characters can no longer grow sixfold when stored and
  broadcast.
- A join asks each video source for one keyframe and stops asking once it
  arrived, instead of a five-step burst to every source; a renegotiation
  only asks for new mids; a client's `request_keyframe` counts once per 2 s
  per requester.
- The recorder's frame decryptor allows a counter jump of 30,000 only before
  its first decrypted frame and 256 after, like the web client, so one
  participant cannot saturate the recording thread.
- `FsSink` creates files with mode 0600 and directories with mode 0700, and
  writes each object through a new temporary file with a random name.
