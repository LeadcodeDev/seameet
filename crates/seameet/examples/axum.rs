//! Embeds `SeaMeetServer` in an axum 0.8 HTTP server.
//!
//! Run: `cargo run --example axum --features sfu`, then connect to
//! `ws://127.0.0.1:3001/ws` with the header `Authorization: Bearer demo-token`.
//! Add `?pid=<uuid>` to join under a fixed identity. `into_incoming` is the
//! part to copy: it turns an axum `WebSocket` into an `IncomingConnection`.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, Query, State};
use axum::http::{header::AUTHORIZATION, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use seameet::{
    Admission, Close, CloseListener, ConnectionContext, ConnectionHandler, ConnectionReader,
    IncomingConnection, ParticipantId, SeaMeetError, SeaMeetServer, Uuid, WsSink,
    DEFAULT_MAX_MESSAGE_SIZE, OUTBOUND_QUEUE_CAP,
};
use tokio::sync::mpsc;

const MEDIA_UDP_PORT: u16 = 10000;
const DEMO_TOKEN: &str = "demo-token";
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const PING_INTERVAL: Duration = Duration::from_secs(10);

struct AxumReader {
    stream: SplitStream<WebSocket>,
}

impl ConnectionReader for AxumReader {
    fn recv(
        &mut self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<String>> + Send + '_>> {
        Box::pin(async move {
            let mut deadline = tokio::time::Instant::now() + IDLE_TIMEOUT;
            loop {
                match tokio::time::timeout_at(deadline, self.stream.next()).await {
                    Ok(Some(Ok(Message::Text(text)))) => return Some(text.as_str().to_owned()),
                    Ok(Some(Ok(Message::Pong(_)))) => {
                        deadline = tokio::time::Instant::now() + IDLE_TIMEOUT;
                    }
                    Ok(Some(Ok(Message::Ping(_) | Message::Binary(_)))) => {}
                    Err(_) | Ok(None | Some(Ok(Message::Close(_)) | Err(_))) => return None,
                }
            }
        })
    }
}

async fn write_loop(
    mut sink: SplitSink<WebSocket, Message>,
    mut rx: mpsc::Receiver<String>,
    mut closing: CloseListener,
) {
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
                if sink.send(Message::Ping(Bytes::new())).await.is_err() {
                    break;
                }
            }
            maybe = rx.recv() => match maybe {
                Some(text) => {
                    if sink.send(Message::Text(text.into())).await.is_err() {
                        break;
                    }
                }
                None => break,
            },
        }
    }
}

async fn send_close(
    sink: &mut SplitSink<WebSocket, Message>,
    rx: &mut mpsc::Receiver<String>,
    close: Close,
) {
    match close.last_message {
        Some(text) => {
            if sink.send(Message::Text(text.into())).await.is_err() {
                return;
            }
        }
        None => {
            while let Some(text) = rx.recv().await {
                if sink.send(Message::Text(text.into())).await.is_err() {
                    return;
                }
            }
        }
    }
    let frame = CloseFrame {
        code: close.code,
        reason: close.reason.into(),
    };
    let _ = sink.send(Message::Close(Some(frame))).await;
}

fn into_incoming(socket: WebSocket, context: ConnectionContext) -> IncomingConnection {
    let (sink, stream) = socket.split();
    let (tx, rx, closing) = WsSink::channel_with_close(OUTBOUND_QUEUE_CAP);
    let writer_task = tokio::spawn(write_loop(sink, rx, closing));
    let writer = tx.with_overflow_abort(writer_task.abort_handle());
    IncomingConnection::new(Box::new(AxumReader { stream }), writer)
        .with_writer_handle(writer_task.abort_handle())
        .with_context(context)
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
}

async fn ws_route(
    State(handler): State<ConnectionHandler>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    if bearer(&headers) != Some(DEMO_TOKEN) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let admission = match params.get("pid") {
        Some(pid) => match pid.parse::<Uuid>() {
            Ok(id) => Admission::identified(ParticipantId::new(id)),
            Err(_) => return StatusCode::BAD_REQUEST.into_response(),
        },
        None => Admission::anonymous(),
    };
    let context = ConnectionContext::new()
        .with_remote_addr(addr)
        .with_admission(admission);
    upgrade
        .max_message_size(DEFAULT_MAX_MESSAGE_SIZE)
        .max_frame_size(DEFAULT_MAX_MESSAGE_SIZE)
        .on_upgrade(move |socket| async move {
            handler.handle(into_incoming(socket, context)).await;
        })
}

fn router(handler: ConnectionHandler) -> Router {
    Router::new()
        .route("/ws", get(ws_route))
        .with_state(handler)
}

async fn build_server(udp_port: u16) -> Result<SeaMeetServer, SeaMeetError> {
    SeaMeetServer::builder()
        .without_listener()
        .local_only()
        .udp_port(udp_port)
        .on_authenticate(|_| async { Err("joins are authenticated over HTTP".to_owned()) })
        .build()
        .await
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let server = build_server(MEDIA_UDP_PORT).await?;
    let app = router(server.connection_handler());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:3001").await?;
    let serve = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    );
    tokio::select! {
        result = server.run_until(async {
            let _ = tokio::signal::ctrl_c().await;
        }) => result?,
        result = serve => result?,
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use seameet::SdpMessage;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    use tokio_tungstenite::tungstenite::{Error, Message as ClientMessage};

    async fn start() -> SocketAddr {
        let server = build_server(0).await.expect("server builds");
        let app = router(server.connection_handler());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("local addr");
        tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        });
        tokio::spawn(async move {
            let _ = server.run().await;
        });
        addr
    }

    fn request(
        addr: SocketAddr,
        token: Option<&str>,
    ) -> tokio_tungstenite::tungstenite::handshake::client::Request {
        let mut request = format!("ws://{addr}/ws")
            .into_client_request()
            .expect("request");
        if let Some(token) = token {
            request.headers_mut().insert(
                "Authorization",
                format!("Bearer {token}").parse().expect("header"),
            );
        }
        request
    }

    #[tokio::test]
    async fn authorized_client_joins_and_gets_ready() {
        let addr = start().await;
        let (mut ws, _) = tokio_tungstenite::connect_async(request(addr, Some(DEMO_TOKEN)))
            .await
            .expect("connect");
        let join = SdpMessage::Join {
            participant: ParticipantId::random(),
            room_id: "demo".into(),
            display_name: None,
            token: None,
            protocol: None,
        };
        ws.send(ClientMessage::Text(
            serde_json::to_string(&join).expect("serialize"),
        ))
        .await
        .expect("send");
        let reply = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(Ok(message)) = ws.next().await {
                if let ClientMessage::Text(text) = message {
                    return serde_json::from_str::<SdpMessage>(&text).ok();
                }
            }
            None
        })
        .await
        .expect("no timeout");
        assert!(matches!(reply, Some(SdpMessage::Ready { .. })), "{reply:?}");
    }

    #[tokio::test]
    async fn missing_token_gets_401() {
        let addr = start().await;
        let result = tokio_tungstenite::connect_async(request(addr, None)).await;
        match result {
            Err(Error::Http(response)) => assert_eq!(response.status().as_u16(), 401),
            other => panic!("expected a 401, got {:?}", other.map(|_| ())),
        }
    }
}
