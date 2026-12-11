use std::sync::Arc;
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
use tokio_tungstenite::tungstenite::Message;
use tracing::{debug, warn};

use crate::signaling::transport::{
    Close, CloseListener, ConnectionReader, IncomingConnection, TransportListener, WsSink,
    OUTBOUND_QUEUE_CAP,
};

/// Largest WebSocket message or frame accepted from a client, in bytes.
pub const MAX_MESSAGE_SIZE: usize = 64 * 1024;

/// Default cap on simultaneously open WebSocket connections.
pub const DEFAULT_MAX_CONNECTIONS: usize = 10_000;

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
        })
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

fn ws_config() -> WebSocketConfig {
    WebSocketConfig {
        max_message_size: Some(MAX_MESSAGE_SIZE),
        max_frame_size: Some(MAX_MESSAGE_SIZE),
        ..WebSocketConfig::default()
    }
}

async fn handshake(
    stream: TcpStream,
    addr: SocketAddr,
    timeout: Duration,
    permit: OwnedSemaphorePermit,
) -> Option<IncomingConnection> {
    let accept = tokio_tungstenite::accept_async_with_config(stream, Some(ws_config()));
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

    Some(IncomingConnection {
        reader: Box::new(WsReader {
            stream: ws_stream,
            idle_timeout: IDLE_TIMEOUT,
        }),
        writer: tx.with_overflow_abort(writer_task.abort_handle()),
        writer_handle: Some(writer_task.abort_handle()),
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
                        match Arc::clone(&self.connections).try_acquire_owned() {
                            Ok(permit) => {
                                self.handshakes.spawn(handshake(
                                    stream,
                                    addr,
                                    self.handshake_timeout,
                                    permit,
                                ));
                            }
                            Err(_) => warn!(%addr, "connection limit reached, dropping connection"),
                        }
                    }
                    Err(e) => warn!("TCP accept error: {e}"),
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
    async fn oversized_text_frame_closes_reader() {
        let (server_io, client_io) = tokio::io::duplex(256 * 1024);
        let server_ws = tokio_tungstenite::WebSocketStream::from_raw_socket(
            server_io,
            Role::Server,
            Some(ws_config()),
        )
        .await;
        let mut client_ws =
            tokio_tungstenite::WebSocketStream::from_raw_socket(client_io, Role::Client, None)
                .await;
        let (_server_sink, server_stream) = server_ws.split();
        let mut reader = WsReader {
            stream: server_stream,
            idle_timeout: Duration::from_secs(5),
        };

        client_ws
            .send(Message::Text("x".repeat(MAX_MESSAGE_SIZE + 1)))
            .await
            .unwrap();
        assert_eq!(reader.recv().await, None);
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
