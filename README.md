# seameet

A modular WebRTC SFU (Selective Forwarding Unit) written in Rust. seameet receives, processes, and re-emits audio/video streams between browser participants in real time.

Built on top of [str0m](https://crates.io/crates/str0m) for the WebRTC stack and [tokio](https://tokio.rs) for async I/O.

[![Crates.io](https://img.shields.io/crates/v/seameet.svg)](https://crates.io/crates/seameet)
[![docs.rs](https://docs.rs/seameet/badge.svg)](https://docs.rs/seameet)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](#license)

## Why an SFU?

In a video conference, every participant produces audio and video streams that need to reach everyone else. There are three ways to architect this:

```
Mesh (P2P)                        MCU                             SFU

 A ──────── B               A ──→ ┌─────┐ ──→ A          A ──→ ┌─────┐ ──→ B
 │ ╲      ╱ │               B ──→ │ Mix │ ──→ B          B ──→ │ Fwd │ ──→ A
 │  ╲    ╱  │               C ──→ │     │ ──→ C          C ──→ │     │ ──→ A
 │   ╲  ╱   │               D ──→ └─────┘ ──→ D          D ──→ └─────┘ ──→ B
 C ──────── D                  decode+mix+encode              forward as-is

 Each uploads N-1 times.    Server decodes, mixes           Each uploads once.
 No server needed, but      into one stream, and            Server only routes
 collapses above 3-4        re-encodes. Very high           packets — no transcoding.
 participants.              CPU cost on server.             See Load test.
```

The SFU model is the sweet spot for real-time conferencing: it removes the upload bottleneck from clients (each stream is sent only once) while keeping server costs low (no transcoding). The server can also make smart forwarding decisions like only relaying the active speaker in high resolution.

seameet implements the SFU approach. The signaling layer (offer/answer, ICE, mute/unmute) runs over WebSocket, and media flows over UDP using RTP/RTCP.

## Architecture

seameet is a single crate. Its public API is the crate root: `SeaMeetServer` and its builder, `ServerEvent`, the wire messages (`SdpMessage`, `ParticipantStatus`), `ParticipantId` and `SeaMeetError`, plus `ConnectionHandler`, `IncomingConnection`, `ConnectionReader`, `WsSink`, `Close` and `CloseListener` for hosts that accept connections themselves. Internally it is organized in modules:

| Module      | Role                                                                                                             |
| ----------- | ---------------------------------------------------------------------------------------------------------------- |
| `domain`    | Shared types and errors (`ParticipantId`, `SeaMeetError`)                                                        |
| `signaling` | WebSocket signaling engine — dispatches join, offer/answer, ICE candidates, mute/unmute, E2EE key exchange, chat |
| `sfu`       | SFU server logic — receives streams and selectively forwards them to other peers (`sfu` feature)                 |
| `rtp`, `codec`, `pipeline` | Media pipeline of the experimental `Room` API (`room` feature, unstable); `rtp` and `pipeline` are reachable there but hidden from the docs |

```
┌────────────────────────────────────────────────────────────────────┐
│                          seameet (facade)                          │
│                                                                    │
│  ┌──────────┐  ┌───────────┐  ┌─────────┐  ┌────────────────┐      │
│  │  codec   │  │ signaling │  │   rtp   │  │    pipeline    │      │
│  │ Opus,VP8 │  │ WebSocket │  │ RTP/RTCP│  │ In/Out chains  │      │
│  └────┬─────┘  └─────┬─────┘  └────┬────┘  └───────┬────────┘      │
│       │              │             │                │              │
│       └──────────────┴─────────────┴────────────────┘              │
│                              │                                     │
│                       ┌──────┴──────┐                              │
│                       │    core     │                              │
│                       │ types+traits│                              │
│                       └─────────────┘                              │
│                                                                    │
│  ┌──────────────────────────────────────────────────────────────┐  │
│  │                     sfu (optional)                           │  │
│  │  SeaMeetServer builder, room routing, ServerEvent stream     │  │
│  └──────────────────────────────────────────────────────────────┘  │
└────────────────────────────────────────────────────────────────────┘
```

## Usage

**Build requirements.** With default features, `sfu` compiles OpenSSL from source (through str0m), so the build machine needs a C compiler, `perl` and `make`. Without the `vendored-openssl` feature it links the system OpenSSL instead and needs `pkg-config` and the OpenSSL headers (`libssl-dev` on Debian). `sfu` pulls about 114 crates and `recording-s3` about 213; the quick start below gives a 34 MB debug binary.

```toml
# System OpenSSL instead of a vendored build
seameet = { version = "0.1", default-features = false, features = ["tungstenite", "sfu"] }
```

### SFU server

For production use, `SeaMeetServer` wraps the SFU into a ready-to-run server with a builder API. It handles WebSocket listener setup, UDP binding, and connection lifecycle automatically.

The builder exposes hooks for authentication, rate limiting, and custom connection handling. Server events (peer connect/disconnect, room create/destroy, auth rejection) are emitted on a broadcast channel.

> **A reachable address is required.** `build()` returns `SeaMeetError::Config` unless `host_ip`, `public_ip` or a specific `udp_bind_ip` is set, because the default ICE candidate is `127.0.0.1`. Call `local_only()` to accept that for local development.

> **Authentication is required.** `build()` returns an error unless you call `on_authenticate(...)` or explicitly opt out for local development with `allow_unauthenticated_joins()` (which logs a loud warning at startup). See the [Security model](#security-model) section for the full picture.

```rust
use seameet::{Admission, SeaMeetServer};

#[tokio::main]
async fn main() {
    let server = SeaMeetServer::builder()
        // Transport
        .ws_addr("0.0.0.0:3001")       // WebSocket signaling endpoint
        .udp_port(10000)                // RTP media port
        .host_ip("192.0.2.10".parse().unwrap()) // address clients reach; or public_ip behind NAT
        // Limits
        .max_room_members(20)
        .max_chat_history(200)
        // Authentication hook: return an Admission (identity, display name,
        // role) or refuse. A join whose participant id differs from
        // Admission::identified(id) is refused.
        .on_authenticate(|req| async move {
            match req.token.as_deref() {
                Some("secret") => Ok(Admission::anonymous()),
                _ => Err("invalid token".into()),
            }
        })
        .build()
        .await
        .expect("server init");

    // Subscribe to server lifecycle events. PeerConnected and RoomCreated
    // are sent once the join is admitted. One event per client message is
    // available apart, from server.message_events().
    let mut events = server.events();
    tokio::spawn(async move {
        while let Ok(event) = events.recv().await {
            println!("{event:?}");
            // ServerEvent::PeerConnected { participant, room_id }
            // ServerEvent::RoomCreated { room_id }
            // ...
            // AuthRejected and RateLimited come on server.rejection_events().
        }
    });

    // Returns Err if the task that reads the UDP media socket dies: the
    // server has then closed every connection and stopped.
    server.run().await.expect("server stopped on a failure");
}
```

A server that ends a connection (shutdown, kick, closed room, newer connection for the same identity, refused join) sends the usual `error` message, then a WebSocket close frame whose code is `4000 + status` (4403 for a kick, 4503 for a shutdown) and whose reason is the error text. A host that accepts connections itself gets the same behaviour by building its sink with `WsSink::channel_with_close` and carrying out the `Close` request in its writer.

The connection lifecycle from browser to SFU:

```
Browser                   WsListener              SignalingEngine            SfuServer
  │                          │                          │                       │
  │   WS connect             │                          │                       │
  │─────────────────────────→│  accept()                │                       │
  │                          │─────────────────────────→│                       │
  │                          │                          │                       │
  │   { "type": "join",      │                          │                       │
  │     "room_id": "abc",    │  on_message(Join)        │                       │
  │     "token": "secret" }  │─────────────────────────→│                       │
  │                          │                          │  on_authenticate()    │
  │                          │                          │──────────────────────→│
  │                          │                          │  Ok(())               │
  │                          │                          │←──────────────────────│
  │                          │                          │                       │
  │                          │                          │  create/join room     │
  │                          │                          │──────────────────────→│
  │   { "type": "ready",     │                          │                       │
  │     "peers": [...] }     │                          │                       │
  │←─────────────────────────│←─────────────────────────│                       │
  │                          │                          │                       │
  │   SDP offer/answer       │                          │   ICE + DTLS          │
  │←────────────────────────→│←────────────────────────→│←─────────────────────→│
  │                          │                          │                       │
  │   RTP/RTCP (UDP) ═══════════════════════════════════════════════════════════
  │                          │                          │                       │
  │   { "type": "mute_video" }                         │                        │
  │─────────────────────────→│─────────────────────────→│  broadcast to room    │
  │                          │                          │──────────────────────→│
```

### System identities

With the `system-apps` feature, the server can attach in-process apps (a recorder, a transcriber) to a room. An app is listed in `room_status.apps` and announced with `app_attached` / `app_detached`. It never appears in `participants`, has no WebRTC peer and does not count toward `max_room_members`.

Each app announces an ECDH key signed by the server's system identity key. Participants send it their E2EE sender keys, and the app decrypts their media frames with a `FrameDecryptor`. Participants compare `system_identity_fingerprint()` to trust the app. Inject a stable key with `system_identity_key(...)`, otherwise a new one is generated at each start.

An app can decrypt everything a participant sends, so the example client asks first. When an app is attached, each participant sees its name, purpose and fingerprint and chooses to allow or refuse it. No sender key is sent before they allow it, and later key rotations follow the same decision. A participant who refuses stays in the call; the app simply cannot decrypt them. While an app holds the keys, a notice stays on screen and the E2EE shield is not green.

Set `VITE_APP_IDENTITY_FINGERPRINT` at build time to the value of `system_identity_fingerprint()` (12 groups of 5 digits, spaces optional) to pin the apps of your deployment. An app that presents another fingerprint is shown as a warning and never receives a key. This needs a stable `system_identity_key(...)` on the server. Without the variable, participants have to compare the fingerprint themselves.

```rust,ignore
use seameet::AppSpec;

let apps = server.system_apps();
let mut recorder = apps.attach("room-42", AppSpec::new("Recorder", "Meeting transcript")?).await?;
let mut decryptor = recorder.take_decryptor().expect("first call");
// For each E2EE RTP payload received from `from`:
let plain = decryptor.decrypt(from, &payload)?;
// Dropping `recorder` detaches the app; `recorder.detach().await` waits for it.
```

### Recording

With the `recording` feature, the server records one Ogg/Opus file per participant. The recorder is a system app named `Recorder`: it is listed in `room_status.apps`, receives the participants' E2EE sender keys and decrypts their audio off the forwarding path. Every file starts at the recording start and all files have the same length; silence fills the gaps.

```rust,ignore
use seameet::{FsSink, SeaMeetServer, ServerEvent};

let server = SeaMeetServer::builder()
    .recording_sink(FsSink::new("/var/lib/seameet/recordings"))
    // ...
    .build()
    .await?;

let mut events = server.events();
let id = server.start_recording("room-42").await?;
// ...
server.stop_recording("room-42").await?;
while let Ok(event) = events.recv().await {
    if let ServerEvent::RecordingFinished { manifest_key, .. } = event {
        println!("recorded {manifest_key}");
    }
}
// After a crash, finish an interrupted recording from its manifest:
let manifest = server.finalize_recording(&format!("{id}/manifest.json")).await?;
```

- **Start and stop.** From Rust with `start_recording` / `stop_recording` (or the `recordings()` handle, usable after `run()`), or from a client with the host-only `start_recording` / `stop_recording` messages. A member gets a 403 and a server without a sink answers 501. A recording stops by itself when the last participant leaves.
- **Clients.** All participants receive `recording_started` and `recording_stopped { reason: stopped | room_closed | failed }`; late joiners see `room_status.recording`. Hosts get `recording:` errors: 409 already recording, 404 not recording, 424 when a participant's audio cannot be decrypted after 10 s, 507 when storage fails.
- **Shared storage.** Each unfinished manifest carries a lease (`lease.owner`, `lease.expires_at`) renewed every 30 s, and recovery or finalisation by another process leaves it alone until it expires; without conditional writes in the sink, two processes reading an expired lease at the same instant can both take it.
- **Events.** `ServerEvent::RecordingStarted`, `RecordingFinished` and `RecordingFailed` carry the recording id, the room and the manifest key.
- **Storage.** Use `FsSink` (a directory), `S3Sink` (an S3-compatible bucket, feature `recording-s3`), or implement `RecordingSink` for another store: `put`, `get` and `create` are required; listing and deletion default to `SinkError::Unsupported`, which turns off recovery, listing and deletion of recordings for that sink. Keys are relative to the sink root:

  | Key | Content |
  | --- | --- |
  | `{recording_id}/manifest.json` | Manifest: status, tracks, presence, mute events, stop reason |
  | `{recording_id}/{participant_id}.opus` | Final file of one participant |
  | `{recording_id}/parts/{participant_id}-{segment}/{chunk}.opus` | Chunks while recording, deleted once finalised |

  ```rust,ignore
  use seameet::recording::{S3Sink, S3SinkConfig};

  let mut config = S3SinkConfig::new("seameet", "us-east-1", "seameet", "seameet-secret");
  config.endpoint = Some("http://127.0.0.1:9000".into());
  config.allow_http = true;
  let sink = S3Sink::new(config)?;
  let server = SeaMeetServer::builder().recording_sink(sink) /* ... */;
  ```

  For local development, `docker compose up -d` at the repository root starts RustFS (an S3-compatible store) on `127.0.0.1:9000` and creates the `seameet` bucket; the `compose.yaml` credentials are `seameet` / `seameet-secret`.

### Room API (experimental)

> **Experimental, behind the `room` feature.** `Room` does not carry media to remote browsers yet: `add_participant` ignores its signaling and processor arguments, and each participant's socket is bound to `127.0.0.1`. Use `SeaMeetServer` (feature `sfu`) for real calls.
>
> **Unstable.** Everything the `room` feature exposes is hidden from the generated documentation and is not covered by semantic versioning: it can change or be removed in any release.

The `Room` is the high-level abstraction for managing participants and media. You create a room, add participants with a signaling backend and a media processor, and react to events asynchronously.

A `Room` internally spawns per-participant tasks that drive the PeerConnection (UDP I/O, SDP commands) and forward RTP packets between all peers following the SFU pattern. Decoded audio frames are published on broadcast channels you can subscribe to via `RoomHandle`.

```rust
use seameet::{Room, RoomConfig, RoomEvent, Passthrough, WsSignaling, ParticipantId};
use tokio_stream::StreamExt;

#[tokio::main]
async fn main() -> Result<(), seameet::SeaMeetError> {
    // 1. Create a room with default settings (30 fps, 20ms audio frames)
    let room = Room::new(RoomConfig {
        name: Some("team-standup".into()),
        max_participants: 10,
        ..Default::default()
    });

    // 2. Subscribe to room-level events (joins, leaves, speech detection)
    let mut events = room.events();

    // 3. Connect a participant via WebSocket signaling.
    //    `Passthrough` means no server-side encoding — raw RTP is forwarded.
    let signaling = WsSignaling::connect("ws://localhost:8080").await?;
    let handle = room.add_participant(
        ParticipantId::random(),
        signaling,
        Passthrough,
    ).await?;

    // 4. The handle gives access to decoded media streams
    let mut audio = handle.audio_rx();
    let mut video = handle.video_rx();

    // 5. React to room lifecycle events
    while let Some(event) = events.next().await {
        match event {
            RoomEvent::ParticipantJoined(pid) => {
                println!("{pid} joined the room");
            }
            RoomEvent::SpeechStarted { participant } => {
                println!("{participant} started speaking");
            }
            RoomEvent::RoomEnded { .. } => break,
            _ => {}
        }
    }
    Ok(())
}
```

The sequence of operations when a participant joins a room:

```
Browser                      Room                     PeerConnection
  │                           │                            │
  │  WsSignaling::connect()   │                            │
  │──────────────────────────→│                            │
  │                           │  add_participant(id, ws)   │
  │                           │───────────────────────────→│ bind UDP socket
  │                           │                            │ spawn drive task
  │                           │                            │ spawn forward task
  │                           │  RoomHandle                │
  │                           │←───────────────────────────│
  │                           │                            │
  │          SDP offer        │                            │
  │──────────────────────────→│  handle.accept_offer(sdp)  │
  │                           │───────────────────────────→│
  │          SDP answer       │                            │
  │←──────────────────────────│←───────────────────────────│
  │                           │                            │
  │       ICE candidates      │                            │
  │←─────────────────────────→│  add_ice_candidate()       │
  │                           │───────────────────────────→│
  │                           │                            │
  │        RTP media ════════════════════════════════════════
  │                           │                            │
  │                           │  RoomEvent::ParticipantJoined
  │                           │──→ event stream            │
```

## Security model

seameet is a **set of building blocks** for video conferencing — the binary and the crates ship with no opinion about your identity provider, your TLS termination, or your rate-limit policy. Every integrator must wire those in. This section makes the boundaries explicit so you don't ship something open by accident.

### Threat model

We assume four kinds of adversary and design accordingly:

| Adversary | What they try | What seameet does about it | What you must do |
|---|---|---|---|
| External attacker | Join a room they don't own; flood the SFU. | `build()` refuses to start without an auth policy; `on_rate_check` hook available. | Implement `on_authenticate` (JWT, OAuth, …) and `on_rate_check`. Terminate TLS upstream. |
| Malicious peer | Impersonate another participant, inject media frames. | E2EE AAD binds frames to a `sender_id` (cross-sender forgery fails). | Verify safety numbers out-of-band when the threat is real. |
| Honest-but-curious SFU operator | Read media; build a social graph. | Media is E2EE (AES-256-GCM, ECDH P-256, DH ratchet every 2 minutes). | Enable E2EE in the client. Understand metadata leakage (below). |
| Compromised signaling / MITM | Substitute peers' E2EE public keys. | Each ECDH key is signed by a per-session ECDSA identity key; safety numbers (SHA-256 of both identity keys) are computed client-side and stay stable across rotations. The example client pins the first identity key seen for a participant id: a different one gets no sender key and its media stays hidden until the user accepts it. | Surface safety numbers in your UI and require user verification for high-stakes calls. Pinning only detects a change; it does not protect the first exchange (below). |

### What E2EE protects — and what it doesn't

**Protected:** audio frame contents, video frame contents (apart from codec headers), chat message contents (when E2EE is enabled).

**Unverified E2EE does not resist an active (malicious) signaling server.** Public keys reach the other participants through the server. A server that replaces them from the first exchange, or adds a participant of its own to the room, receives the sender keys like any other member and can decrypt the call. Identity pinning only detects a key that changes after that first exchange. The only protection is to compare safety numbers out of band, which is why the example client shows a green shield only when every participant has been verified.

**Not protected** — the SFU operator can still observe:
- the participant graph (who is in which room with whom);
- presence and join/leave events;
- per-frame size and inter-arrival timing (reveals voice activity, codec bitrate);
- mute/unmute state, screen-share start/stop (sent in plaintext via signaling);
- `display_name` (sent in plaintext on `chat_message` for UI rendering).

### Known limits to document to your users

- **Insider impersonation.** All peers in a room share the same symmetric `senderKey` per participant. A peer who obtains another peer's key (e.g. via a compromised endpoint) can encrypt frames that pass MAC validation. There is no per-frame signing key today; this is a deliberate design choice we may revisit.
- **No rotation on leave.** A departing peer is not rotated out immediately: the DH ratchet every 2 minutes provides forward secrecy. At each rotation the new key is sent to every room member, media switches to it 1.5 s later, and the previous key is dropped 5 s after that.
- **No rotation on join.** A joining peer cannot decrypt past frames (they never had the old key) but is not given a fresh key generation; rotation happens on the regular DH ratchet (every 2 minutes) instead.
- **The identity lasts as long as the tab.** The demo keeps the identity key in `sessionStorage` next to the participant id, so a page reload presents the identity the others already pinned. Script running on the page can read it. A participant who comes back with the same id from a new tab or after clearing site data has a new identity: the others send it nothing and its media stays hidden until each of them accepts the new identity in the banner or in the E2EE panel.
- **E2EE is forced on in the demo.** The lobby enables it for every participant and the example server calls `require_e2ee(true)`, which only checks that each participant announced a well-formed key: the SFU cannot see whether media is encrypted.

## Load test

`crates/seameet/tests/load.rs` starts a `SeaMeetServer`, joins N synthetic participants to one room through its `ConnectionHandler`, and has each one send media over real UDP (ICE, DTLS, SRTP): 50 audio packets of 120 bytes and 30 video frames of 3 × 1100 bytes per second. After a 2 s warm-up it reads `SeaMeetServer::stats()` and prints packets received, forwarded and delivered per second, plus drops and send errors.

```bash
SEAMEET_LOAD_PARTICIPANTS=8 SEAMEET_LOAD_SECS=10 \
  cargo test -p seameet --features sfu --release --test load -- --ignored --nocapture
```

Measured on an Apple M2 Max (12 cores), release build, 10 s window. The synthetic participants run in the same process as the server, so these numbers are a lower bound for the server alone.

| Participants | Received/s | Forwarded/s | Delivered/s | Dropped |
| ------------ | ---------- | ----------- | ----------- | ------- |
| 8            | 1 127      | 7 886       | 7 886       | 0       |
| 16           | 2 243      | 33 557      | 33 419      | 838     |
| 24           | 2 561      | 58 169      | 55 069      | 7 344   |
| 32           | 1 943      | 60 196      | 57 174      | 270     |

Forwarding saturates around 60 000 packets per second in this setup: from 24 participants the senders no longer reach their nominal rate (140 packets per second each) and the server starts dropping packets at its per-receiver queues. With 48 participants not every participant completes ICE within 60 s.

## Production checklist

Use this list before exposing seameet to anyone outside your local machine.

- [ ] **Authentication.** Implement `on_authenticate` to verify a real token (JWT, OAuth introspection, your session store). Treat `allow_unauthenticated_joins()` as `--dangerous-dev-mode`.
- [ ] **Rate limiting.** Implement `on_rate_check`. The example uses an in-memory fixed-window counter (200 messages per second per participant) that does not survive restarts and does not coordinate across instances — wire it to Redis or your existing limiter in production.
- [ ] **TLS termination upstream.** seameet listens in plain `ws://`. Put nginx, Caddy, or your cloud load balancer in front and serve `wss://`. Forward the original client IP via `X-Forwarded-For` for your auth/rate-limit logic.
- [ ] **CORS & origin validation.** Restrict the WebSocket Origin header at the reverse proxy.
- [ ] **Message size.** seameet rejects WebSocket messages over 256 KiB (`max_message_size`) with error 413 and close code 1009, caps chat content at 8 KiB once escaped as JSON and closes connections whose outbound queue overflows; cap request sizes at the proxy as well.
- [ ] **Audit trail.** Subscribe to `server.events()` and `server.rejection_events()` and ship both streams to your log aggregator. Track `AuthRejected`, `RateLimited` (on `rejection_events()`), `PeerConnected`, `RoomCreated`/`Destroyed` at minimum.
- [ ] **Logging hygiene.** Set `RUST_LOG` to `info` or higher in production. Tokens may appear in `warn`-level logs when rejected; redact them in your log pipeline if you cannot lower the level.
- [ ] **Public IP / NAT.** Call `host_ip(...)` and, behind NAT, `public_ip(...)` on the builder, or ICE will fail for remote peers. The library reads no environment variable; the example maps `HOST_IP` and `PUBLIC_IP` to these calls.
- [ ] **Resource ceilings.** seameet enforces per-room limits (`max_room_members`, `max_chat_history`) and a global one on the number of rooms (`max_rooms`, unset by default); set `max_rooms` to what the host can carry. The listener allows 128 connections per IP address (`max_connections_per_ip`); behind a reverse proxy every connection has the proxy's address, so limit per client at the proxy and pass `None`.
- [ ] **E2EE on by default** for end-user-facing deployments, as the example does.
- [ ] **Safety-number UX.** Decide whether your users need to verify safety numbers and surface them prominently if so.

## Deployment limits

- **Media is UDP only.** The SFU opens a single UDP port for RTP/RTCP and offers no TCP or TLS fallback. Clients on networks that block outbound UDP cannot send or receive media.
- **One process holds all state.** Rooms, participants, chat history and recordings in progress live in the memory of one server process. You cannot spread a room across instances, and a restart ends every call.
- **No ICE server by default.** The demo frontend contacts no STUN or TURN server unless you set `VITE_ICE_SERVERS`, so client addresses are not sent to a third party.

## Demo app

A complete video-conferencing application lives in `examples/meet/` with a React + TypeScript frontend and the Rust SFU server.

### Development

```bash
# Start the SFU server without authentication (from the repository root)
SEAMEET_ALLOW_UNAUTHENTICATED=true cargo run -p meet

# In another terminal, start the frontend dev server
cd examples/meet/frontend
pnpm install
npm run dev
```

The server listens on `ws://localhost:3001` (signaling) and UDP port `10000` (media). The frontend dev server runs on `http://localhost:5173`.

The server refuses to start until an authentication mode is configured. `SEAMEET_ALLOW_UNAUTHENTICATED=true` admits anyone and is meant for a local machine only; see the variables below for the other modes, and [Authentication and roles](#authentication-and-roles) to join as host and record.

### Docker

```bash
# Build and run the SFU server
docker build -f examples/meet/server/Dockerfile -t seameet-server .
docker run -p 3001:3001 -p 3002:3002 -p 10000:10000/udp \
  -e SEAMEET_ALLOW_UNAUTHENTICATED=true \
  -e SEAMEET_ALLOWED_ORIGINS=http://localhost:8080 seameet-server

# Build and run the frontend
docker build -t seameet-frontend examples/meet/frontend
docker run -p 8080:8080 seameet-frontend
```

Both images run as a non-root user. The server image is built with the `s3` feature and checks `GET /healthz` on port 3002, which answers 503 once shutdown has started; recordings go to `/var/lib/seameet/recordings`, a volume, unless `SEAMEET_RECORDING_DIR` is set. The image sets no authentication mode: the container exits at startup unless one is passed, as `SEAMEET_ALLOW_UNAUTHENTICATED=true` does above for a local test.

For a call on a domain with TLS on port 443 (Caddy, coturn), see [deploy/README.md](deploy/README.md).

Environment variables for the server:

| Variable             | Default                | Description                                                                                  |
| -------------------- | ---------------------- | -------------------------------------------------------------------------------------------- |
| `SEAMEET_WS_ADDR`    | `0.0.0.0:3001`         | Address of the WebSocket listener |
| `SEAMEET_BEHIND_PROXY` | `false`              | `true` when a reverse proxy terminates TLS: removes the per-IP connection cap and keys the HTTP auth throttle on the first address of `X-Forwarded-For` (the proxy must set it, and must be the only way in). WebSocket auth failures are then not throttled per client; limit them at the proxy. Any other value than `true`/`false`/`1`/`0` is a startup error |
| `UDP_PORT`           | `10000`                | UDP port for RTP media                                                                       |
| `PUBLIC_IP`          | unset                  | Public IP for ICE candidates (required behind NAT)                                           |
| `HOST_IP`            | auto-detect            | Local IP advertised as the ICE host candidate. The example detects the outbound interface when unset; the library itself never does |
| `SEAMEET_JWKS_URL`, `SEAMEET_OIDC_ISSUER`, `SEAMEET_OIDC_AUDIENCE` | unset | JWKS (OIDC) mode: RS256 tokens are checked against the keys at the URL, with this issuer and audience. All three are required together; if only some are set the server exits at startup and names the missing ones. The URL must be `https://`; the keys are fetched without following redirects, up to 256 KiB, every 300 s and again (at most every 30 s) when a token names an unknown `kid` |
| `SEAMEET_PID_NAMESPACE` | built-in UUID      | JWKS mode: UUID v5 namespace used to derive the participant id from the token `sub`           |
| `SEAMEET_AUTH_TOKEN` | unset                  | Shared-secret mode: the secret is checked on `POST /rooms/:id/participants` and on the WebSocket `Join`. Ignored when JWKS is configured. This secret and `SEAMEET_HOST_TOKEN` must be at least 32 characters. After 5 failed attempts in a minute, an address is refused for a minute on both routes |
| `SEAMEET_ALLOW_UNAUTHENTICATED` | `false`     | `true` starts the server in open mode, where anyone can join as a member. Refused together with JWKS or `SEAMEET_AUTH_TOKEN`. **With no JWKS, no `SEAMEET_AUTH_TOKEN` and this unset, the server exits at startup** |
| `SEAMEET_HOST_TOKEN` | unset                  | Shared-secret and open modes: a participant who presents this secret joins as host. Must differ from `SEAMEET_AUTH_TOKEN`; refused with JWKS. When unset, nobody is host. In open mode a wrong host token is refused instead of admitted as member |
| `SEAMEET_SYSTEM_IDENTITY_KEY` | generated at start | Secret key (64 hexadecimal characters, for example from `openssl rand -hex 32`) that signs the announcements of server apps such as the recorder. The server logs its fingerprint at startup; build the frontend with that value in `VITE_APP_IDENTITY_FINGERPRINT`. When unset the fingerprint changes at every start and cannot be pinned |
| `SEAMEET_RECORDING_SHUTDOWN_GRACE_SECS` | `30` | Seconds given to recordings to stop and finalise after SIGTERM, apart from the 5 s given to connections. Set it below the orchestrator's termination grace period |
| `SEAMEET_ALLOWED_ORIGINS` | local dev origins | Comma-separated browser origins allowed by CORS on the HTTP API (ports 3000 and 5173 on localhost by default) |
| `RUST_LOG`           | `meet=info,str0m=warn` | Log filter                                                                                   |

#### Authentication and roles

The example server runs in exactly one of three modes. A participant is a `member` unless the mode's single rule below makes them `host`. Only a host can start and stop a recording from the client, and the Record button is shown to hosts only.

| Mode | Selected by | Who can join | Who is host |
| ---- | ----------- | ------------ | ----------- |
| JWKS (OIDC) | `SEAMEET_JWKS_URL`, `SEAMEET_OIDC_ISSUER` and `SEAMEET_OIDC_AUDIENCE` | Holders of a valid token | A token with `seameet_role: "host"` and `seameet_room` equal to the room being joined |
| Shared secret | `SEAMEET_AUTH_TOKEN` | Whoever presents `SEAMEET_AUTH_TOKEN` or `SEAMEET_HOST_TOKEN` | Whoever presents `SEAMEET_HOST_TOKEN` |
| Open | `SEAMEET_ALLOW_UNAUTHENTICATED=true` | Anyone | Whoever presents `SEAMEET_HOST_TOKEN` |

The token is sent as `Authorization: Bearer <token>` on `POST /rooms/:id/participants` and as the `token` field of the WebSocket `join` message.

**Host secret.** `SEAMEET_HOST_TOKEN` is one secret for the whole server: whoever holds it is host of every room they join, and several holders can be host of the same room. Use a long random value and give it only to people allowed to record. When one host per room matters, use JWKS, where the token names the room. The demo frontend takes its token from the URL fragment, which the browser does not send to the web server:

```bash
export SEAMEET_HOST_TOKEN=$(openssl rand -hex 32)
SEAMEET_ALLOW_UNAUTHENTICATED=true cargo run -p meet
# host:    http://localhost:5173/#token=$SEAMEET_HOST_TOKEN
# members: http://localhost:5173/
```

In shared-secret mode members open the page with `#token=<SEAMEET_AUTH_TOKEN>` in the same way. The token is kept in `sessionStorage` for the tab and removed from the address bar.

**JWT claims.** In JWKS mode the token is an RS256 JWT whose header `kid` names a key of the JWKS document. `exp`, `iss`, `aud` and `sub` are required: `exp` must be in the future, `iss` and `aud` must match the configured issuer and audience, and a token missing any of them is refused. `nbf`, when present, must be in the past. The server reads these claims:

| Claim | Required | Meaning |
| ----- | -------- | ------- |
| `sub` | yes | Identity. The participant id is the UUID v5 of `sub` in `SEAMEET_PID_NAMESPACE`, so the same user keeps the same id across sessions, and a `join` that claims another id is refused |
| `name` | no | Display name; it replaces the one the client sends |
| `seameet_role` | no | `"host"` or `"member"`. Absent or any other value means member |
| `seameet_room` | no | Room id the role applies to. `"host"` is granted only when this equals the room being joined, so a host token for one room is a member token in any other |

```json
{
  "iss": "https://idp.example.com/realms/meet",
  "aud": "seameet",
  "sub": "user-42",
  "exp": 1790000000,
  "name": "Ada",
  "seameet_role": "host",
  "seameet_room": "calm-fox-k3x9q2m7p4r8t"
}
```

Build-time variables for the frontend (read by Vite, passed as `--build-arg` to the Docker build):

| Variable           | Default | Description |
| ------------------ | ------- | ----------- |
| `VITE_ICE_SERVERS` | empty   | JSON array of `RTCIceServer` entries, e.g. `[{"urls":"turn:turn.example.com:3478","username":"u","credential":"c"}]`. Empty means no STUN or TURN server. The value is shipped in the bundle, so any credential in it is public |
| `VITE_WS_URL` | `wss://<host>:3001` | Signaling URL, for example `wss://meet.example.com/ws` behind a proxy. Empty keeps the default (`ws://` over plain HTTP) |
| `VITE_HTTP_URL` | `https://<host>:3002` | HTTP API base URL, for example `https://meet.example.com/api`; `/rooms/...` is appended. Empty keeps the default |
| `VITE_APP_IDENTITY_FINGERPRINT` | empty | Fingerprint that server apps (recorder, transcriber) must present before a participant can send them E2EE keys, as returned by `system_identity_fingerprint()`. Empty means no check: participants compare the fingerprint themselves |

Run-time variable for the frontend image:

| Variable | Default | Description |
| -------- | ------- | ----------- |
| `SEAMEET_CONNECT_SRC` | `wss://$host:3001 ws://$host:3001 https://$host:3002 http://$host:3002` | Sources allowed in the `connect-src` of the Content-Security-Policy, rendered at container start. Behind a proxy, for example `wss://meet.example.com https://meet.example.com`. Only variables named `SEAMEET_*` are substituted (`NGINX_ENVSUBST_FILTER=^SEAMEET_`), so nginx's own `$host` is left alone |

## Feature flags

The `seameet` crate uses feature flags to keep the dependency tree lean:

| Flag          | Default | What it enables                                       |
| ------------- | ------- | ----------------------------------------------------- |
| `tungstenite` | yes     | WebSocket signaling transport via `tokio-tungstenite` |
| `vendored-openssl` | yes | With `sfu` or `room`: compiles OpenSSL from source for the DTLS of str0m. Turn default features off to link the system OpenSSL instead |
| `sfu`         | no      | `SeaMeetServer`, its builder and the signaling engine (without `tungstenite` there is no listener: embed it through `connection_handler()`) |
| `opus-ffi`    | no      | **Unstable.** Native Opus encoder/decoder through FFI bindings for the `Room` API (implies `room`) |
| `room`        | no      | **Unstable.** Experimental in-process `Room` API and its media pipeline (`pipeline`, `rtp` modules); hidden from the docs, no semver guarantee |
| `system-apps` | no      | System identities: apps attached to a room that decrypt E2EE media (implies `sfu`) |
| `recording`   | no      | Per-participant audio recording through a `RecordingSink`, with the `FsSink` adapter (implies `system-apps`) |
| `recording-s3` | no     | `S3Sink`: recording storage in an S3-compatible bucket (implies `recording`) |

To embed `SeaMeetServer` in your own HTTP server, use `without_listener()` and
`connection_handler()`. `crates/seameet/examples/axum.rs` does it on axum 0.8 with
authentication at the HTTP layer: `cargo run --example axum --features sfu`.

```toml
# SFU server
seameet = { version = "0.1", features = ["sfu"] }

# Signaling engine and WebSocket transport only
seameet = "0.1"

# With native codecs
seameet = { version = "0.1", features = ["sfu", "opus-ffi"] }
```

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT) at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in seameet by you, as defined in the Apache-2.0 license, shall be dual licensed as above, without any additional terms or conditions.
