# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project
adheres to [Semantic Versioning](https://semver.org/).

## [Unreleased]

### Changed

- seameet is published as a single crate. The former `seameet-core`,
  `-signaling`, `-rtp`, `-codec`, `-pipeline` and `-sfu` crates are modules,
  and the optional parts are the `tungstenite`, `sfu`, `opus-ffi` and
  `vp8-ffi` features.
- A connection joins exactly one room. Sender, room and addressee of every
  message are taken from the connection.
- `WsSink` is a bounded queue; a full queue closes the connection.

### Security

- Signaling bounds message size, outbound queues, open connections, chat
  content and messages sent before `join`.
- The SFU only binds a UDP source to the participant whose `Rtc` accepts it.
