use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use seameet_core::SeaMeetError;
use std::net::SocketAddr;

use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tracing::{debug, warn};

use crate::transport::{ConnectionReader, IncomingConnection, TransportListener};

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
            loop {
                match tokio::time::timeout(self.idle_timeout, self.stream.next()).await {
                    // Idle timeout expired — treat as dead connection.
                    Err(_elapsed) => return None,
                    // Valid text frame.
                    Ok(Some(Ok(Message::Text(t)))) => return Some(t.to_string()),
                    // Close frame or stream exhausted.
                    Ok(Some(Ok(Message::Close(_)))) | Ok(None) => return None,
                    // Ping / Pong / Binary — reset the idle timer and loop.
                    Ok(Some(Ok(_))) => continue,
                    // Transport error.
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
}

impl WsListener {
    /// Binds a TCP listener on the given address and returns a new `WsListener`.
    pub async fn bind(addr: &str) -> Result<Self, SeaMeetError> {
        let listener = TcpListener::bind(addr).await?;
        Ok(Self {
            listener,
            handshakes: JoinSet::new(),
            handshake_timeout: HANDSHAKE_TIMEOUT,
        })
    }

    /// Returns the local address the listener is bound to.
    pub fn local_addr(&self) -> Result<std::net::SocketAddr, SeaMeetError> {
        self.listener.local_addr().map_err(SeaMeetError::Io)
    }
}

async fn handshake(
    stream: TcpStream,
    addr: SocketAddr,
    timeout: Duration,
) -> Option<IncomingConnection> {
    let ws = match tokio::time::timeout(timeout, tokio_tungstenite::accept_async(stream)).await {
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
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();

    // Writer task: pumps from the mpsc channel into the WS sink, and
    // periodically sends Ping frames so the read-side idle timer does
    // not expire on live-but-quiet connections.
    let mut sink = ws_sink;
    let writer_task = tokio::spawn(async move {
        let mut ping = tokio::time::interval(PING_INTERVAL);
        ping.tick().await;
        loop {
            tokio::select! {
                maybe = rx.recv() => match maybe {
                    Some(text) => {
                        if sink.send(Message::Text(text)).await.is_err() {
                            break;
                        }
                    }
                    None => break,
                },
                _ = ping.tick() => {
                    if sink.send(Message::Ping(Vec::new())).await.is_err() {
                        break;
                    }
                }
            }
        }
    });

    Some(IncomingConnection {
        reader: Box::new(WsReader {
            stream: ws_stream,
            idle_timeout: IDLE_TIMEOUT,
        }),
        writer: tx,
        writer_handle: Some(writer_task.abort_handle()),
    })
}

impl TransportListener for WsListener {
    async fn accept(&mut self) -> Option<IncomingConnection> {
        loop {
            tokio::select! {
                accepted = self.listener.accept() => match accepted {
                    Ok((stream, addr)) => {
                        debug!(%addr, "new TCP connection");
                        self.handshakes.spawn(handshake(stream, addr, self.handshake_timeout));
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
        assert!(listener.handshakes.is_empty(), "the stalled handshake was dropped");
    }
}
