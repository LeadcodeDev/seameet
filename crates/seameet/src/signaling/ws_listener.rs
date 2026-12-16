use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::domain::SeaMeetError;
use futures_util::{SinkExt, StreamExt};
use std::net::SocketAddr;

use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinSet;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, WebSocketConfig};
use tokio_tungstenite::tungstenite::{self, Message};
use tracing::{debug, warn};

use crate::signaling::transport::{
    Close, CloseListener, ConnectionContext, ConnectionReader, IncomingConnection,
    TransportListener, WsSink, OUTBOUND_QUEUE_CAP,
};

/// Default largest WebSocket message or frame accepted from a client, in
/// bytes. An offer with every codec costs about 6 KB per participant, so this
/// covers a room of 40.
pub const DEFAULT_MAX_MESSAGE_SIZE: usize = 256 * 1024;

const MESSAGE_TOO_BIG: &str = "message too big";
const CLOSE_MESSAGE_TOO_BIG: u16 = 1009;
const ERROR_FLUSH_TIMEOUT: Duration = Duration::from_secs(1);

/// Default cap on simultaneously open WebSocket connections.
pub const DEFAULT_MAX_CONNECTIONS: usize = 10_000;

/// Default cap on simultaneously open WebSocket connections from one IP
/// address.
pub const DEFAULT_MAX_CONNECTIONS_PER_IP: usize = 128;

const ACCEPT_ERROR_PAUSE: Duration = Duration::from_millis(100);

/// How long to wait for any frame before treating the connection as dead.
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// How often to send a WS Ping to keep the read timer from expiring on
/// live-but-quiet connections.  Browsers auto-respond with Pong frames.
const PING_INTERVAL: Duration = Duration::from_secs(10);

/// WebSocket reader wrapping a `tokio_tungstenite` stream split.
///
/// Generic over the underlying I/O type so it can be unit-tested with
/// an in-memory duplex stream instead of a real TCP socket.
struct WsReader<S> {
    stream: futures_util::stream::SplitStream<tokio_tungstenite::WebSocketStream<S>>,
    idle_timeout: Duration,
    sink: Option<WsSink>,
    max_message_size: usize,
}

impl<S> WsReader<S> {
    async fn refuse_oversized(&mut self) {
        let Some(sink) = self.sink.take() else {
            return;
        };
        warn!(
            limit = self.max_message_size,
            "message over the size limit, closing"
        );
        let error = serde_json::to_string(&crate::signaling::SdpMessage::Error {
            code: 413,
            message: format!(
                "{MESSAGE_TOO_BIG}: limit is {} bytes",
                self.max_message_size
            ),
        })
        .ok();
        if sink.close(Close::new(CLOSE_MESSAGE_TOO_BIG, MESSAGE_TOO_BIG, error)) {
            let _ = tokio::time::timeout(ERROR_FLUSH_TIMEOUT, sink.closed()).await;
        }
    }
}

impl<S> ConnectionReader for WsReader<S>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    fn recv(
        &mut self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<String>> + Send + '_>> {
        Box::pin(async move {
            let mut deadline = tokio::time::Instant::now() + self.idle_timeout;
            loop {
                match tokio::time::timeout_at(deadline, self.stream.next()).await {
                    Err(_elapsed) => return None,
                    Ok(Some(Ok(Message::Text(t)))) => return Some(t.to_string()),
                    Ok(Some(Ok(Message::Pong(_)))) => {
                        deadline = tokio::time::Instant::now() + self.idle_timeout;
                    }
                    Ok(Some(Ok(Message::Close(_)))) | Ok(None) => return None,
                    Ok(Some(Ok(_))) => continue,
                    Ok(Some(Err(tungstenite::Error::Capacity(_)))) => {
                        self.refuse_oversized().await;
                        return None;
                    }
                    Ok(Some(Err(_))) => return None,
                }
            }
        })
    }
}

/// How long a client may take to complete the WebSocket handshake.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// WebSocket transport listener backed by `tokio_tungstenite`.
///
/// Accepts TCP connections and runs each WebSocket handshake in its own
/// task under [`HANDSHAKE_TIMEOUT`], so a slow or silent client only delays
/// itself. Returns [`IncomingConnection`]s ready for the signaling engine.
pub struct WsListener {
    listener: TcpListener,
    handshakes: JoinSet<Option<IncomingConnection>>,
    handshake_timeout: Duration,
    connections: Arc<Semaphore>,
    per_address: AddressSlots,
    max_message_size: usize,
}

#[derive(Clone, Default)]
struct AddressSlots {
    open: Arc<Mutex<HashMap<IpAddr, usize>>>,
    max: Option<usize>,
}

struct AddressSlot {
    open: Arc<Mutex<HashMap<IpAddr, usize>>>,
    ip: IpAddr,
}

impl AddressSlots {
    fn new(max: Option<usize>) -> Self {
        Self {
            open: Arc::default(),
            max,
        }
    }

    fn try_take(&self, ip: IpAddr) -> Option<AddressSlot> {
        let mut open = self.open.lock().ok()?;
        let count = open.entry(ip).or_insert(0);
        if self.max.is_some_and(|max| *count >= max) {
            return None;
        }
        *count += 1;
        Some(AddressSlot {
            open: Arc::clone(&self.open),
            ip,
        })
    }

    #[cfg(test)]
    fn open_from(&self, ip: IpAddr) -> usize {
        self.open
            .lock()
            .map(|open| open.get(&ip).copied().unwrap_or(0))
            .unwrap_or(0)
    }
}

impl Drop for AddressSlot {
    fn drop(&mut self) {
        let Ok(mut open) = self.open.lock() else {
            return;
        };
        if let Some(count) = open.get_mut(&self.ip) {
            *count -= 1;
            if *count == 0 {
                open.remove(&self.ip);
            }
        }
    }
}

struct ConnectionPermit {
    _global: OwnedSemaphorePermit,
    _address: AddressSlot,
}

impl WsListener {
    /// Binds a TCP listener on the given address and returns a new `WsListener`.
    pub async fn bind(addr: &str) -> Result<Self, SeaMeetError> {
        let listener = TcpListener::bind(addr).await?;
        Ok(Self {
            listener,
            handshakes: JoinSet::new(),
            handshake_timeout: HANDSHAKE_TIMEOUT,
            connections: Arc::new(Semaphore::new(DEFAULT_MAX_CONNECTIONS)),
            per_address: AddressSlots::new(Some(DEFAULT_MAX_CONNECTIONS_PER_IP)),
            max_message_size: DEFAULT_MAX_MESSAGE_SIZE,
        })
    }

    /// Caps the connections open at once from one IP address; `None` removes
    /// the cap. Behind a reverse proxy every connection comes from the
    /// proxy's address: limit per client there and pass `None` here.
    pub fn with_max_connections_per_ip(mut self, max: Option<usize>) -> Self {
        self.per_address = AddressSlots::new(max);
        self
    }

    /// Caps the size of a message or frame from a client. A client that
    /// sends more gets an error 413 and the connection is closed with code
    /// 1009. Default: [`DEFAULT_MAX_MESSAGE_SIZE`].
    pub fn with_max_message_size(mut self, bytes: usize) -> Self {
        self.max_message_size = bytes;
        self
    }

    /// Caps the number of simultaneously open connections.
    pub fn with_max_connections(mut self, max: usize) -> Self {
        self.connections = Arc::new(Semaphore::new(max));
        self
    }

    /// Returns the local address the listener is bound to.
    pub fn local_addr(&self) -> Result<std::net::SocketAddr, SeaMeetError> {
        self.listener.local_addr().map_err(SeaMeetError::Io)
    }
}

fn ws_config(max_message_size: usize) -> WebSocketConfig {
    WebSocketConfig {
        max_message_size: Some(max_message_size),
        max_frame_size: Some(max_message_size),
        ..WebSocketConfig::default()
    }
}

async fn handshake(
    stream: TcpStream,
    addr: SocketAddr,
    timeout: Duration,
    max_message_size: usize,
    permit: ConnectionPermit,
) -> Option<IncomingConnection> {
    let accept =
        tokio_tungstenite::accept_async_with_config(stream, Some(ws_config(max_message_size)));
    let ws = match tokio::time::timeout(timeout, accept).await {
        Ok(Ok(ws)) => ws,
        Ok(Err(e)) => {
            warn!(%addr, "WebSocket handshake failed: {e}");
            return None;
        }
        Err(_) => {
            warn!(%addr, "WebSocket handshake timed out");
            return None;
        }
    };

    let (ws_sink, ws_stream) = ws.split();
    let (tx, rx, closing) = WsSink::channel_with_close(OUTBOUND_QUEUE_CAP);

    let writer_task = tokio::spawn(async move {
        let _permit = permit;
        write_loop(ws_sink, rx, closing).await;
    });

    let writer = tx.with_overflow_abort(writer_task.abort_handle());
    Some(IncomingConnection {
        reader: Box::new(WsReader {
            stream: ws_stream,
            idle_timeout: IDLE_TIMEOUT,
            sink: Some(writer.clone()),
            max_message_size,
        }),
        writer,
        writer_handle: Some(writer_task.abort_handle()),
        context: ConnectionContext::new().with_remote_addr(addr),
    })
}

/// Pumps queued messages into the WebSocket and sends a Ping every
/// [`PING_INTERVAL`] so the read-side idle timer does not expire on a
/// live-but-quiet connection. Ends on a write error, when every sink is
/// dropped, or after carrying out a close request.
async fn write_loop<S>(mut sink: S, mut rx: mpsc::Receiver<String>, mut closing: CloseListener)
where
    S: futures_util::Sink<Message> + Unpin,
{
    let mut ping = tokio::time::interval(PING_INTERVAL);
    ping.tick().await;
    loop {
        tokio::select! {
            biased;
            close = closing.requested() => {
                rx.close();
                send_close(&mut sink, &mut rx, close).await;
                break;
            }
            _ = ping.tick() => {
                if sink.send(Message::Ping(Vec::new())).await.is_err() {
                    break;
                }
            }
            maybe = rx.recv() => match maybe {
                Some(text) => {
                    if sink.send(Message::Text(text)).await.is_err() {
                        break;
                    }
                }
                None => break,
            },
        }
    }
}

async fn send_close<S>(sink: &mut S, rx: &mut mpsc::Receiver<String>, close: Close)
where
    S: futures_util::Sink<Message> + Unpin,
{
    match close.last_message {
        Some(text) => {
            if sink.send(Message::Text(text)).await.is_err() {
                return;
            }
        }
        None => {
            while let Some(text) = rx.recv().await {
                if sink.send(Message::Text(text)).await.is_err() {
                    return;
                }
            }
        }
    }
    let frame = CloseFrame {
        code: CloseCode::from(close.code),
        reason: close.reason.into(),
    };
    let _ = sink.send(Message::Close(Some(frame))).await;
}

impl TransportListener for WsListener {
    async fn accept(&mut self) -> Option<IncomingConnection> {
        loop {
            tokio::select! {
                accepted = self.listener.accept() => match accepted {
                    Ok((stream, addr)) => {
                        debug!(%addr, "new TCP connection");
                        let Ok(global) = Arc::clone(&self.connections).try_acquire_owned() else {
                            warn!(%addr, "connection limit reached, dropping connection");
                            continue;
                        };
                        let Some(address) = self.per_address.try_take(addr.ip()) else {
                            warn!(%addr, "connection limit for this address reached, dropping connection");
                            continue;
                        };
                        self.handshakes.spawn(handshake(
                            stream,
                            addr,
                            self.handshake_timeout,
                            self.max_message_size,
                            ConnectionPermit {
                                _global: global,
                                _address: address,
                            },
                        ));
                    }
                    Err(e) => {
                        warn!("TCP accept error: {e}");
                        tokio::time::sleep(ACCEPT_ERROR_PAUSE).await;
                    }
                },
                Some(done) = self.handshakes.join_next(), if !self.handshakes.is_empty() => {
                    if let Ok(Some(conn)) = done {
                        return Some(conn);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::SinkExt;
    use tokio_tungstenite::tungstenite::protocol::Role;

    #[tokio::test]
    async fn reader_returns_text_then_none_after_idle_timeout() {
        let (server_io, client_io) = tokio::io::duplex(4096);
        let server_ws =
            tokio_tungstenite::WebSocketStream::from_raw_socket(server_io, Role::Server, None)
                .await;
        let mut client_ws =
            tokio_tungstenite::WebSocketStream::from_raw_socket(client_io, Role::Client, None)
                .await;
        let (_server_sink, server_stream) = server_ws.split();
        let mut reader = WsReader {
            stream: server_stream,
            idle_timeout: Duration::from_millis(150),
            sink: None,
            max_message_size: DEFAULT_MAX_MESSAGE_SIZE,
        };

        // A text frame is delivered.
        client_ws
            .send(Message::Text("hello".to_string()))
            .await
            .unwrap();
        assert_eq!(reader.recv().await, Some("hello".to_string()));

        // Then the client goes silent → idle timeout → recv returns None.
        assert_eq!(reader.recv().await, None);

        // Keep client end alive so the socket isn't closed prematurely.
        let _ = client_ws;
    }

    #[tokio::test]
    async fn oversized_message_gets_an_error_then_a_close_frame() {
        let mut listener = WsListener::bind("127.0.0.1:0")
            .await
            .unwrap()
            .with_max_message_size(1024);
        let addr = listener.local_addr().unwrap();
        let client = tokio::spawn(async move {
            let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}"))
                .await
                .unwrap();
            ws.send(Message::Text("x".repeat(1000))).await.unwrap();
            ws.send(Message::Text("x".repeat(1025))).await.unwrap();
            let mut seen = Vec::new();
            while let Some(Ok(msg)) = ws.next().await {
                let last = msg.is_close();
                seen.push(msg);
                if last {
                    break;
                }
            }
            seen
        });
        let mut conn = tokio::time::timeout(Duration::from_secs(2), listener.accept())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(conn.reader.recv().await.map(|t| t.len()), Some(1000));
        assert_eq!(conn.reader.recv().await, None);
        drop(conn);

        let seen = tokio::time::timeout(Duration::from_secs(2), client)
            .await
            .unwrap()
            .unwrap();
        let Some((Message::Close(Some(frame)), before)) = seen.split_last() else {
            panic!("no close frame: {seen:?}");
        };
        assert_eq!(u16::from(frame.code), CLOSE_MESSAGE_TOO_BIG);
        let [Message::Text(error)] = before else {
            panic!("expected one error before the close: {before:?}");
        };
        let error: crate::signaling::SdpMessage = serde_json::from_str(error).unwrap();
        assert!(matches!(
            error,
            crate::signaling::SdpMessage::Error { code: 413, .. }
        ));
    }

    #[tokio::test]
    async fn default_limit_accepts_an_offer_for_a_full_room() {
        let mut listener = WsListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let offer = "x".repeat(25 * 6_000);
        let sent = offer.len();
        let client = tokio::spawn(async move {
            let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}"))
                .await
                .unwrap();
            ws.send(Message::Text(offer)).await.unwrap();
            ws
        });
        let mut conn = tokio::time::timeout(Duration::from_secs(2), listener.accept())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(conn.reader.recv().await.map(|t| t.len()), Some(sent));
        let _ws = client.await.unwrap();
    }

    #[tokio::test]
    async fn client_pings_do_not_keep_reader_alive() {
        let (server_io, client_io) = tokio::io::duplex(4096);
        let server_ws =
            tokio_tungstenite::WebSocketStream::from_raw_socket(server_io, Role::Server, None)
                .await;
        let mut client_ws =
            tokio_tungstenite::WebSocketStream::from_raw_socket(client_io, Role::Client, None)
                .await;
        let (_server_sink, server_stream) = server_ws.split();
        let mut reader = WsReader {
            stream: server_stream,
            idle_timeout: Duration::from_millis(200),
            sink: None,
            max_message_size: DEFAULT_MAX_MESSAGE_SIZE,
        };

        let pinger = tokio::spawn(async move {
            loop {
                if client_ws.send(Message::Ping(Vec::new())).await.is_err() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        });
        let started = tokio::time::Instant::now();
        assert_eq!(reader.recv().await, None);
        assert!(started.elapsed() < Duration::from_millis(400));
        pinger.abort();
    }

    async fn written_after_close(close: Close) -> Vec<Message> {
        let (server_io, client_io) = tokio::io::duplex(64 * 1024);
        let server_ws =
            tokio_tungstenite::WebSocketStream::from_raw_socket(server_io, Role::Server, None)
                .await;
        let mut client_ws =
            tokio_tungstenite::WebSocketStream::from_raw_socket(client_io, Role::Client, None)
                .await;
        let (server_sink, _server_stream) = server_ws.split();
        let (tx, rx, closing) = WsSink::channel_with_close(8);
        assert!(tx.send("queued 1".into()));
        assert!(tx.send("queued 2".into()));
        assert!(tx.close(close));

        tokio::time::timeout(Duration::from_secs(2), write_loop(server_sink, rx, closing))
            .await
            .expect("writer ends after the close");
        assert!(tx.is_closed());

        let mut seen = Vec::new();
        while let Some(Ok(msg)) = client_ws.next().await {
            let last = msg.is_close();
            seen.push(msg);
            if last {
                break;
            }
        }
        seen
    }

    #[tokio::test]
    async fn close_with_a_last_message_skips_the_backlog() {
        let seen = written_after_close(Close::new(4403, "kicked", Some("bye".into()))).await;
        let Some((Message::Close(Some(frame)), before)) = seen.split_last() else {
            panic!("no close frame: {seen:?}");
        };
        assert_eq!(before, [Message::Text("bye".into())]);
        assert_eq!(u16::from(frame.code), 4403);
        assert_eq!(frame.reason, "kicked");
    }

    #[tokio::test]
    async fn close_without_a_last_message_flushes_the_queue() {
        let seen = written_after_close(Close::new(1008, "join refused", None)).await;
        let Some((Message::Close(Some(frame)), before)) = seen.split_last() else {
            panic!("no close frame: {seen:?}");
        };
        assert_eq!(
            before,
            [
                Message::Text("queued 1".into()),
                Message::Text("queued 2".into())
            ]
        );
        assert_eq!(u16::from(frame.code), 1008);
    }

    #[tokio::test]
    async fn connection_cap_defers_second_handshake() {
        let mut listener = WsListener::bind("127.0.0.1:0")
            .await
            .unwrap()
            .with_max_connections(1);
        let addr = listener.local_addr().unwrap();

        let first = tokio::spawn(async move {
            tokio_tungstenite::connect_async(format!("ws://{addr}"))
                .await
                .map(|(ws, _)| ws)
        });
        let conn = tokio::time::timeout(Duration::from_secs(2), listener.accept())
            .await
            .expect("first connection is accepted");
        assert!(conn.is_some());
        let _first_ws = first.await.unwrap().unwrap();

        let second =
            tokio::spawn(
                async move { tokio_tungstenite::connect_async(format!("ws://{addr}")).await },
            );
        let result = tokio::time::timeout(Duration::from_millis(500), listener.accept()).await;
        assert!(result.is_err(), "second connection gets no handshake");
        second.abort();
    }

    #[tokio::test]
    async fn one_address_cannot_take_every_slot() {
        let mut listener = WsListener::bind("127.0.0.1:0")
            .await
            .unwrap()
            .with_max_connections_per_ip(Some(1));
        let addr = listener.local_addr().unwrap();

        let first = tokio::spawn(async move {
            tokio_tungstenite::connect_async(format!("ws://{addr}"))
                .await
                .map(|(ws, _)| ws)
        });
        let conn = tokio::time::timeout(Duration::from_secs(2), listener.accept())
            .await
            .expect("first connection is accepted");
        assert!(conn.is_some());
        let first_ws = first.await.unwrap().unwrap();

        let second =
            tokio::spawn(
                async move { tokio_tungstenite::connect_async(format!("ws://{addr}")).await },
            );
        let result = tokio::time::timeout(Duration::from_millis(500), listener.accept()).await;
        assert!(
            result.is_err(),
            "second connection from the address is dropped"
        );
        assert!(second.await.unwrap().is_err());
        assert_eq!(listener.per_address.open_from(addr.ip()), 1);

        drop(first_ws);
        drop(conn);
        let freed = async {
            while listener.per_address.open_from(addr.ip()) != 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(2), freed)
            .await
            .expect("slot released when the connection ends");
    }

    #[test]
    fn address_slots_count_per_ip_and_release_on_drop() {
        let slots = AddressSlots::new(Some(2));
        let a = IpAddr::from([10, 0, 0, 1]);
        let b = IpAddr::from([10, 0, 0, 2]);
        let first = slots.try_take(a).unwrap();
        let _second = slots.try_take(a).unwrap();
        assert!(slots.try_take(a).is_none());
        assert!(slots.try_take(b).is_some());
        drop(first);
        assert!(slots.try_take(a).is_some());
        assert!(AddressSlots::new(None).try_take(a).is_some());
    }

    #[tokio::test]
    async fn silent_client_does_not_block_other_handshakes() {
        let mut listener = WsListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let _silent = tokio::net::TcpStream::connect(addr).await.unwrap();
        let client = tokio::spawn(async move {
            tokio_tungstenite::connect_async(format!("ws://{addr}"))
                .await
                .map(|(ws, _)| ws)
        });

        let conn = tokio::time::timeout(Duration::from_secs(2), listener.accept())
            .await
            .expect("accept must not wait for the silent client");
        assert!(conn.is_some());
        let _ws = client.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn stalled_handshake_times_out() {
        let mut listener = WsListener::bind("127.0.0.1:0").await.unwrap();
        listener.handshake_timeout = Duration::from_millis(100);
        let addr = listener.local_addr().unwrap();

        let _silent = tokio::net::TcpStream::connect(addr).await.unwrap();
        let result = tokio::time::timeout(Duration::from_millis(500), listener.accept()).await;
        assert!(result.is_err(), "no connection is produced");
        assert!(
            listener.handshakes.is_empty(),
            "the stalled handshake was dropped"
        );
    }
}
