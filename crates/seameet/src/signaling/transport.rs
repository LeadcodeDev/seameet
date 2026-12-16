use std::future::Future;
use std::pin::Pin;

use std::net::SocketAddr;

use tokio::sync::{mpsc, watch};

use crate::domain::Admission;

/// Maximum number of outbound messages queued per connection.
pub const OUTBOUND_QUEUE_CAP: usize = 1024;

/// Longest close reason a WebSocket close frame can carry, in bytes.
const MAX_CLOSE_REASON_BYTES: usize = 123;

/// The server's request to end a connection, for the transport to carry out.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Close {
    /// WebSocket close code. Server decisions use `4000 + status`, for
    /// example 4403 for a kick and 4503 for a shutdown.
    pub code: u16,
    /// Short reason, at most 123 bytes.
    pub reason: String,
    /// Text to send right before closing. When set it replaces whatever is
    /// still queued; when `None` the queue is flushed first.
    pub last_message: Option<String>,
}

impl Close {
    pub(crate) fn new(code: u16, reason: &str, last_message: Option<String>) -> Self {
        let mut end = reason.len().min(MAX_CLOSE_REASON_BYTES);
        while !reason.is_char_boundary(end) {
            end -= 1;
        }
        Self {
            code,
            reason: reason[..end].to_owned(),
            last_message,
        }
    }
}

/// Receives the [`Close`] request of a connection. Held by the task that
/// writes to the transport.
#[derive(Debug)]
pub struct CloseListener {
    rx: watch::Receiver<Option<Close>>,
}

impl CloseListener {
    /// Resolves once the server asks to close the connection. Never
    /// resolves if every sink is dropped without asking.
    pub async fn requested(&mut self) -> Close {
        loop {
            let requested = match self.rx.wait_for(Option::is_some).await {
                Ok(slot) => slot.clone(),
                Err(_) => break,
            };
            if let Some(close) = requested {
                return close;
            }
        }
        std::future::pending().await
    }
}

/// Bounded outbound message sink for one connection.
#[derive(Clone, Debug)]
pub struct WsSink {
    tx: mpsc::Sender<String>,
    on_overflow: Option<tokio::task::AbortHandle>,
    close: Option<watch::Sender<Option<Close>>>,
}

impl WsSink {
    /// Creates a sink and its receiving half with the given queue capacity.
    pub fn channel(capacity: usize) -> (WsSink, mpsc::Receiver<String>) {
        let (tx, rx) = mpsc::channel(capacity);
        (
            WsSink {
                tx,
                on_overflow: None,
                close: None,
            },
            rx,
        )
    }

    /// Like [`Self::channel`], for a transport that can close gracefully.
    /// The writer must watch the [`CloseListener`]: on a request it sends
    /// [`Close::last_message`] (or flushes the queue when there is none),
    /// closes the transport with the code and reason, then drops the
    /// receiver. A connection whose sink comes from [`Self::channel`] is
    /// closed by aborting its writer task shortly after the final error is
    /// queued.
    pub fn channel_with_close(capacity: usize) -> (WsSink, mpsc::Receiver<String>, CloseListener) {
        let (mut sink, rx) = Self::channel(capacity);
        let (close_tx, close_rx) = watch::channel(None);
        sink.close = Some(close_tx);
        (sink, rx, CloseListener { rx: close_rx })
    }

    /// Asks the transport to close. Returns false when no writer listens
    /// for it. Only the first request counts.
    pub(crate) fn close(&self, close: Close) -> bool {
        let Some(tx) = &self.close else {
            return false;
        };
        if tx.receiver_count() == 0 {
            return false;
        }
        tx.send_if_modified(|slot| {
            if slot.is_some() {
                return false;
            }
            *slot = Some(close);
            true
        });
        true
    }

    /// Aborts the given task when the queue overflows.
    pub fn with_overflow_abort(mut self, handle: tokio::task::AbortHandle) -> WsSink {
        self.on_overflow = Some(handle);
        self
    }

    /// Queues a message without waiting. Returns false when it was not queued. A full queue aborts the writer task (if any), which closes the connection.
    pub fn send(&self, msg: String) -> bool {
        match self.tx.try_send(msg) {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Full(_)) => {
                if let Some(handle) = &self.on_overflow {
                    handle.abort();
                }
                false
            }
            Err(mpsc::error::TrySendError::Closed(_)) => false,
        }
    }

    /// Returns true when the receiving half is gone.
    pub fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }

    pub(crate) fn same_channel(&self, other: &WsSink) -> bool {
        self.tx.same_channel(&other.tx)
    }

    /// Resolves when the receiving half is gone.
    pub async fn closed(&self) {
        self.tx.closed().await
    }
}

/// Reads incoming text messages from a connection.
///
/// Implementations wrap transport-specific read halves (WebSocket stream,
/// HTTP long-poll, etc.) and present a uniform `recv()` interface to the
/// signaling engine.
pub trait ConnectionReader: Send + 'static {
    /// Returns the next text message, or `None` when the connection closes.
    fn recv(&mut self) -> Pin<Box<dyn Future<Output = Option<String>> + Send + '_>>;
}

/// What the transport knows about a connection before its first message.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct ConnectionContext {
    /// Peer address of the connection, when the transport knows it.
    pub remote_addr: Option<SocketAddr>,
    /// Admission the host already granted, which replaces `on_authenticate`.
    pub admission: Option<Admission>,
}

impl ConnectionContext {
    /// An empty context.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the peer address.
    pub fn with_remote_addr(mut self, addr: SocketAddr) -> Self {
        self.remote_addr = Some(addr);
        self
    }

    /// Sets the admission granted by the host.
    pub fn with_admission(mut self, admission: Admission) -> Self {
        self.admission = Some(admission);
        self
    }
}

/// A newly accepted connection, ready for the signaling engine.
///
/// The `writer` channel is transport-agnostic — the adapter spawns its own
/// task to pump messages from this channel into the real transport sink.
#[non_exhaustive]
pub struct IncomingConnection {
    /// Reader half of the connection.
    pub reader: Box<dyn ConnectionReader>,
    /// Sender for outbound text messages.
    pub writer: WsSink,
    /// Handle to the writer task.  Aborting this when the read half
    /// closes ensures the channel receiver is dropped promptly, making
    /// `prune_stale` (which checks `sink.is_closed()`) reliable.
    pub writer_handle: Option<tokio::task::AbortHandle>,
    /// What the transport or the host knows about the connection.
    pub context: ConnectionContext,
}

impl IncomingConnection {
    /// A connection read from `reader` and written through `writer`.
    pub fn new(reader: Box<dyn ConnectionReader>, writer: WsSink) -> Self {
        Self {
            reader,
            writer,
            writer_handle: None,
            context: ConnectionContext::new(),
        }
    }

    /// Sets the writer task aborted when the read half closes.
    pub fn with_writer_handle(mut self, handle: tokio::task::AbortHandle) -> Self {
        self.writer_handle = Some(handle);
        self
    }

    /// Sets the connection context.
    pub fn with_context(mut self, context: ConnectionContext) -> Self {
        self.context = context;
        self
    }
}

/// Accepts incoming connections from a specific transport.
///
/// Each call to [`accept`](TransportListener::accept) blocks until a new
/// connection is ready, returning `None` when the listener shuts down.
#[cfg(feature = "tungstenite")]
pub trait TransportListener: Send + 'static {
    /// Waits for the next connection.
    fn accept(&mut self) -> impl Future<Output = Option<IncomingConnection>> + Send;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn full_sink_aborts_overflow_handle() {
        let task = tokio::spawn(std::future::pending::<()>());
        let (sink, _rx) = WsSink::channel(1);
        let sink = sink.with_overflow_abort(task.abort_handle());
        assert!(sink.send("a".into()));
        assert!(!sink.send("b".into()));
        assert!(task.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn close_reaches_the_listener_once() {
        let (sink, _rx, mut listener) = WsSink::channel_with_close(1);
        assert!(sink.clone().close(Close::new(4403, "kicked", None)));
        assert!(sink.close(Close::new(4503, "later", None)));
        assert_eq!(listener.requested().await.code, 4403);
    }

    #[test]
    fn close_without_a_listener_is_refused() {
        let (plain, _rx) = WsSink::channel(1);
        assert!(!plain.close(Close::new(4403, "kicked", None)));
        let (sink, _rx, listener) = WsSink::channel_with_close(1);
        drop(listener);
        assert!(!sink.close(Close::new(4403, "kicked", None)));
    }

    #[test]
    fn close_reason_fits_a_close_frame() {
        let close = Close::new(4000, &"é".repeat(100), None);
        assert_eq!(close.reason.len(), 122);
    }
}
