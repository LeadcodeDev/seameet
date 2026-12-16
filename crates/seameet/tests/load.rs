#![cfg(feature = "sfu")]

use std::future::Future;
use std::net::{IpAddr, Ipv4Addr};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use seameet::{
    ConnectionHandler, ConnectionReader, IncomingConnection, ParticipantId, SdpMessage,
    SeaMeetServer, ServerStats, Uuid, WsSink,
};
use str0m::change::{SdpAnswer, SdpPendingOffer};
use str0m::media::{Direction, MediaKind, Mid};
use str0m::net::{Protocol, Receive};
use str0m::rtp::ExtensionValues;
use str0m::{Candidate, Event, Input, Output, Rtc};
use tokio::net::UdpSocket;
use tokio::sync::mpsc;

const ROOM: &str = "load";
const LOCALHOST: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
const AUDIO_PERIOD: Duration = Duration::from_millis(20);
const AUDIO_TICKS: u32 = 960;
const AUDIO_PAYLOAD: usize = 120;
const VIDEO_PERIOD: Duration = Duration::from_millis(33);
const VIDEO_TICKS: u32 = 2970;
const DEFAULT_VIDEO_PACKETS_PER_FRAME: u64 = 3;
const VIDEO_PAYLOAD: usize = 1100;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(60);
const WARMUP: Duration = Duration::from_secs(2);
const OUTBOUND_QUEUE: usize = 1024;

struct Shared {
    connected: AtomicUsize,
    delivered: AtomicU64,
    stop: AtomicBool,
    epoch: Instant,
    measuring: AtomicBool,
    video_delays_us: Mutex<Vec<u64>>,
    video_packets_per_frame: usize,
}

impl Shared {
    fn stamp(&self, now: Instant) -> [u8; 8] {
        (now.duration_since(self.epoch).as_micros() as u64).to_be_bytes()
    }

    fn record_video(&self, payload: &[u8], now: Instant) {
        if !self.measuring.load(Ordering::Relaxed) || payload.len() != VIDEO_PAYLOAD {
            return;
        }
        let Some(stamp) = payload.get(1..9).and_then(|b| <[u8; 8]>::try_from(b).ok()) else {
            return;
        };
        let sent = u64::from_be_bytes(stamp);
        let received = now.duration_since(self.epoch).as_micros() as u64;
        if let Ok(mut delays) = self.video_delays_us.lock() {
            delays.push(received.saturating_sub(sent));
        }
    }
}

fn percentile(sorted: &[u64], p: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let index = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted[index]
}

struct Negotiated {
    audio_mid: Mid,
    video_mid: Mid,
    audio_pt: u8,
    video_pt: u8,
}

fn env_or(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn first_pt(sdp: &str, kind: &str) -> u8 {
    sdp.lines()
        .find(|l| l.starts_with(&format!("m={kind} ")))
        .and_then(|l| l.split_whitespace().nth(3))
        .and_then(|pt| pt.parse().ok())
        .expect("payload type in answer")
}

fn offer(rtc: &mut Rtc, slots: usize) -> (String, SdpPendingOffer, Mid, Mid) {
    let mut api = rtc.sdp_api();
    let audio_mid = api.add_media(MediaKind::Audio, Direction::SendRecv, None, None);
    let video_mid = api.add_media(MediaKind::Video, Direction::SendRecv, None, None);
    for _ in 1..slots {
        api.add_media(MediaKind::Audio, Direction::SendRecv, None, None);
        api.add_media(MediaKind::Video, Direction::SendRecv, None, None);
    }
    let (offer, pending) = api.apply().expect("offer");
    (offer.to_sdp_string(), pending, audio_mid, video_mid)
}

struct ChannelReader(mpsc::UnboundedReceiver<String>);

impl ConnectionReader for ChannelReader {
    fn recv(&mut self) -> Pin<Box<dyn Future<Output = Option<String>> + Send + '_>> {
        Box::pin(self.0.recv())
    }
}

struct Signaling {
    tx: mpsc::UnboundedSender<String>,
    rx: mpsc::Receiver<String>,
}

impl Signaling {
    fn connect(handler: ConnectionHandler) -> Self {
        let (in_tx, in_rx) = mpsc::unbounded_channel();
        let (writer, out_rx) = WsSink::channel(OUTBOUND_QUEUE);
        let conn = IncomingConnection {
            reader: Box::new(ChannelReader(in_rx)),
            writer,
            writer_handle: None,
        };
        tokio::spawn(async move { handler.handle(conn).await });
        Self {
            tx: in_tx,
            rx: out_rx,
        }
    }

    fn send(&self, msg: &SdpMessage) {
        self.tx
            .send(serde_json::to_string(msg).expect("json"))
            .expect("connection open");
    }

    async fn expect(&mut self, wanted: impl Fn(&SdpMessage) -> bool) -> SdpMessage {
        loop {
            let raw = tokio::time::timeout(CONNECT_TIMEOUT, self.rx.recv())
                .await
                .expect("signaling timeout")
                .expect("connection closed");
            match serde_json::from_str::<SdpMessage>(&raw) {
                Ok(SdpMessage::Error { code, message }) => panic!("{code}: {message}"),
                Ok(m) if wanted(&m) => return m,
                _ => {}
            }
        }
    }
}

async fn negotiate(
    signaling: &mut Signaling,
    pid: ParticipantId,
    rtc: &mut Rtc,
    slots: usize,
) -> Negotiated {
    signaling.send(&SdpMessage::Join {
        participant: pid,
        room_id: ROOM.into(),
        display_name: None,
        token: None,
    });
    signaling
        .expect(|m| matches!(m, SdpMessage::Ready { .. }))
        .await;

    let (sdp, pending, audio_mid, video_mid) = offer(rtc, slots);
    signaling.send(&SdpMessage::Offer {
        from: pid,
        to: None,
        room_id: ROOM.into(),
        sdp,
    });
    let SdpMessage::Answer { sdp, .. } = signaling
        .expect(|m| matches!(m, SdpMessage::Answer { .. }))
        .await
    else {
        unreachable!()
    };
    let answer = SdpAnswer::from_sdp_string(&sdp).expect("answer sdp");
    rtc.sdp_api()
        .accept_answer(pending, answer)
        .expect("accept answer");
    Negotiated {
        audio_mid,
        video_mid,
        audio_pt: first_pt(&sdp, "audio"),
        video_pt: first_pt(&sdp, "video"),
    }
}

async fn drain(
    rtc: &mut Rtc,
    socket: &UdpSocket,
    connected: &mut bool,
    shared: &Shared,
) -> Instant {
    loop {
        match rtc.poll_output().expect("poll_output") {
            Output::Transmit(t) => {
                let _ = socket.send_to(&t.contents, t.destination).await;
            }
            Output::Timeout(at) => return at,
            Output::Event(Event::Connected) => {
                *connected = true;
                shared.connected.fetch_add(1, Ordering::Relaxed);
            }
            Output::Event(Event::RtpPacket(packet)) => {
                shared.delivered.fetch_add(1, Ordering::Relaxed);
                shared.record_video(&packet.payload, Instant::now());
            }
            Output::Event(_) => {}
        }
    }
}

struct Sender {
    audio_seq: u64,
    video_seq: u64,
    audio_time: u32,
    video_time: u32,
    next_audio: Instant,
    next_video: Instant,
}

impl Sender {
    fn new(now: Instant) -> Self {
        Self {
            audio_seq: 1,
            video_seq: 1,
            audio_time: 0,
            video_time: 0,
            next_audio: now,
            next_video: now,
        }
    }

    fn due(&self) -> Instant {
        self.next_audio.min(self.next_video)
    }

    fn send(&mut self, rtc: &mut Rtc, n: &Negotiated, now: Instant, shared: &Shared) {
        let mut api = rtc.direct_api();
        while self.next_audio <= now {
            if let Some(tx) = api.stream_tx_by_mid(n.audio_mid, None) {
                let _ = tx.write_rtp(
                    n.audio_pt.into(),
                    self.audio_seq.into(),
                    self.audio_time,
                    now,
                    false,
                    ExtensionValues::default(),
                    false,
                    vec![0xF8; AUDIO_PAYLOAD],
                );
            }
            self.audio_seq += 1;
            self.audio_time = self.audio_time.wrapping_add(AUDIO_TICKS);
            self.next_audio += AUDIO_PERIOD;
        }
        while self.next_video <= now {
            if let Some(tx) = api.stream_tx_by_mid(n.video_mid, None) {
                let packets = shared.video_packets_per_frame;
                for i in 0..packets {
                    let mut payload = vec![0u8; VIDEO_PAYLOAD];
                    payload[0] = if i == 0 { 0x10 } else { 0x00 };
                    payload[1..9].copy_from_slice(&shared.stamp(Instant::now()));
                    let _ = tx.write_rtp(
                        n.video_pt.into(),
                        self.video_seq.into(),
                        self.video_time,
                        now,
                        i + 1 == packets,
                        ExtensionValues::default(),
                        true,
                        payload,
                    );
                    self.video_seq += 1;
                }
            }
            self.video_time = self.video_time.wrapping_add(VIDEO_TICKS);
            self.next_video += VIDEO_PERIOD;
        }
    }
}

async fn participant(handler: ConnectionHandler, index: u128, slots: usize, shared: Arc<Shared>) {
    let socket = UdpSocket::bind((LOCALHOST, 0)).await.expect("udp bind");
    let local = socket.local_addr().expect("udp addr");
    let mut rtc = Rtc::builder().set_rtp_mode(true).build();
    rtc.add_local_candidate(Candidate::host(local, Protocol::Udp).expect("candidate"));

    let pid = ParticipantId::new(Uuid::from_u128(index + 1));
    let mut signaling = Signaling::connect(handler);
    let negotiated = negotiate(&mut signaling, pid, &mut rtc, slots).await;
    let Signaling { tx: _open, mut rx } = signaling;
    let drain_signaling = tokio::spawn(async move { while rx.recv().await.is_some() {} });

    let mut connected = false;
    let mut sender: Option<Sender> = None;
    let mut buf = vec![0u8; 2048];
    while !shared.stop.load(Ordering::Relaxed) {
        let timeout = drain(&mut rtc, &socket, &mut connected, &shared).await;
        let now = Instant::now();
        if connected {
            sender.get_or_insert_with(|| Sender::new(now)).send(
                &mut rtc,
                &negotiated,
                now,
                &shared,
            );
        }
        let wake = sender
            .as_ref()
            .map_or(timeout, |s| s.due().min(timeout))
            .min(now + AUDIO_PERIOD);
        tokio::select! {
            r = socket.recv_from(&mut buf) => {
                if let Ok((len, source)) = r {
                    if let Ok(rcv) = Receive::new(Protocol::Udp, source, local, &buf[..len]) {
                        let _ = rtc.handle_input(Input::Receive(Instant::now(), rcv));
                    }
                }
            }
            _ = tokio::time::sleep_until(wake.into()) => {
                let _ = rtc.handle_input(Input::Timeout(Instant::now()));
            }
        }
    }
    drain_signaling.abort();
}

fn per_second(before: u64, after: u64, elapsed: Duration) -> f64 {
    after.saturating_sub(before) as f64 / elapsed.as_secs_f64()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn sfu_load() {
    let participants = env_or("SEAMEET_LOAD_PARTICIPANTS", 8).max(2) as usize;
    let secs = env_or("SEAMEET_LOAD_SECS", 10).max(1);
    let video_packets_per_frame = env_or(
        "SEAMEET_LOAD_VIDEO_PACKETS",
        DEFAULT_VIDEO_PACKETS_PER_FRAME,
    )
    .max(1) as usize;
    let bwe_kbps = env_or("SEAMEET_LOAD_BWE_KBPS", 0) as u32;

    let mut builder = SeaMeetServer::builder();
    if bwe_kbps > 0 {
        builder = builder.bwe_kbps(bwe_kbps);
    }
    let server = builder
        .without_listener()
        .udp_bind_ip(LOCALHOST)
        .host_ip(LOCALHOST)
        .udp_port(0)
        .max_room_members(participants)
        .allow_unauthenticated_joins()
        .build()
        .await
        .expect("server build");

    let shared = Arc::new(Shared {
        connected: AtomicUsize::new(0),
        delivered: AtomicU64::new(0),
        stop: AtomicBool::new(false),
        epoch: Instant::now(),
        measuring: AtomicBool::new(false),
        video_delays_us: Mutex::new(Vec::new()),
        video_packets_per_frame,
    });
    let clients: Vec<_> = (0..participants)
        .map(|i| {
            tokio::spawn(participant(
                server.connection_handler(),
                i as u128,
                participants,
                Arc::clone(&shared),
            ))
        })
        .collect();

    let deadline = Instant::now() + CONNECT_TIMEOUT;
    while shared.connected.load(Ordering::Relaxed) < participants {
        assert!(
            Instant::now() < deadline,
            "connected {}",
            shared.connected.load(Ordering::Relaxed)
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::sleep(WARMUP).await;

    shared.measuring.store(true, Ordering::Relaxed);
    let start: ServerStats = server.stats().await;
    let delivered_start = shared.delivered.load(Ordering::Relaxed);
    let started = Instant::now();
    tokio::time::sleep(Duration::from_secs(secs)).await;
    let end: ServerStats = server.stats().await;
    let delivered_end = shared.delivered.load(Ordering::Relaxed);
    let elapsed = started.elapsed();
    shared.measuring.store(false, Ordering::Relaxed);

    shared.stop.store(true, Ordering::Relaxed);
    for client in clients {
        client.await.expect("participant task");
    }
    server.shutdown_handle().shutdown();

    println!(
        "participants={participants} secs={:.1} received/s={:.0} forwarded/s={:.0} delivered/s={:.0} dropped={} send_errors={}",
        elapsed.as_secs_f64(),
        per_second(start.packets_received, end.packets_received, elapsed),
        per_second(start.packets_forwarded, end.packets_forwarded, elapsed),
        per_second(delivered_start, delivered_end, elapsed),
        end.packets_dropped - start.packets_dropped,
        end.send_errors - start.send_errors,
    );

    let mut delays = shared
        .video_delays_us
        .lock()
        .map(|d| d.clone())
        .unwrap_or_default();
    delays.sort_unstable();
    let video_kbps = video_packets_per_frame as f64 * VIDEO_PAYLOAD as f64 * 8.0
        / VIDEO_PERIOD.as_secs_f64()
        / 1000.0;
    println!(
        "video kbit/s per sender={video_kbps:.0} per receiver={:.0} delay_ms p50={:.1} p99={:.1} max={:.1} samples={}",
        video_kbps * (participants - 1) as f64,
        percentile(&delays, 0.5) as f64 / 1000.0,
        percentile(&delays, 0.99) as f64 / 1000.0,
        delays.last().copied().unwrap_or(0) as f64 / 1000.0,
        delays.len(),
    );

    assert_eq!(end.participants, participants);
    assert!(end.packets_received > start.packets_received);
    assert!(end.packets_forwarded > start.packets_forwarded);
    assert!(delivered_end > delivered_start);
}
