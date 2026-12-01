use std::future::Future;
use std::pin::Pin;

use tokio::sync::mpsc;

/// Maximum number of outbound messages queued per connection.
pub const OUTBOUND_QUEUE_CAP: usize = 1024;

/// Bounded outbound message sink for one connection.
#[derive(Clone, Debug)]
pub struct WsSink {
    tx: mpsc::Sender<String>,
    on_overflow: Option<tokio::task::AbortHandle>,
}

impl WsSink {
    /// Creates a sink and its receiving half with the given queue capacity.
    pub fn channel(capacity: usize) -> (WsSink, mpsc::Receiver<String>) {
        let (tx, rx) = mpsc::channel(capacity);
        (
            WsSink {
                tx,
                on_overflow: None,
            },
            rx,
        )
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

/// A newly accepted connection, ready for the signaling engine.
///
/// The `writer` channel is transport-agnostic — the adapter spawns its own
/// task to pump messages from this channel into the real transport sink.
pub struct IncomingConnection {
    /// Reader half of the connection.
    pub reader: Box<dyn ConnectionReader>,
    /// Sender for outbound text messages.
    pub writer: WsSink,
    /// Handle to the writer task.  Aborting this when the read half
    /// closes ensures the channel receiver is dropped promptly, making
    /// `prune_stale` (which checks `sink.is_closed()`) reliable.
    pub writer_handle: Option<tokio::task::AbortHandle>,
}

/// Accepts incoming connections from a specific transport.
///
/// Each call to [`accept`](TransportListener::accept) blocks until a new
/// connection is ready, returning `None` when the listener shuts down.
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
}
