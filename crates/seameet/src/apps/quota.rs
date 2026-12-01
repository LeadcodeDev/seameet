use std::sync::Arc;

use dashmap::mapref::entry::Entry;
use dashmap::DashMap;
use tokio::sync::mpsc;

use crate::domain::ParticipantId;

pub(crate) trait Attributed {
    fn sender(&self) -> Option<ParticipantId>;
}

pub(crate) enum Refused<T> {
    OverQuota(T),
    Full(T),
    Closed(T),
}

impl<T> std::fmt::Debug for Refused<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::OverQuota(_) => "OverQuota",
            Self::Full(_) => "Full",
            Self::Closed(_) => "Closed",
        })
    }
}

#[derive(Debug)]
struct InFlight {
    per_sender: usize,
    counts: DashMap<ParticipantId, usize>,
}

impl InFlight {
    fn acquire(&self, from: ParticipantId) -> bool {
        let mut count = self.counts.entry(from).or_insert(0);
        if *count >= self.per_sender {
            return false;
        }
        *count += 1;
        true
    }

    fn release(&self, from: ParticipantId) {
        if let Entry::Occupied(mut entry) = self.counts.entry(from) {
            if *entry.get() <= 1 {
                entry.remove();
            } else {
                *entry.get_mut() -= 1;
            }
        }
    }
}

#[derive(Debug)]
pub(crate) struct QuotaSender<T> {
    tx: mpsc::Sender<T>,
    in_flight: Arc<InFlight>,
}

impl<T> Clone for QuotaSender<T> {
    fn clone(&self) -> Self {
        Self {
            tx: self.tx.clone(),
            in_flight: Arc::clone(&self.in_flight),
        }
    }
}

#[derive(Debug)]
pub(crate) struct QuotaReceiver<T> {
    rx: mpsc::Receiver<T>,
    in_flight: Arc<InFlight>,
}

pub(crate) fn channel<T: Attributed>(
    capacity: usize,
    per_sender: usize,
) -> (QuotaSender<T>, QuotaReceiver<T>) {
    let (tx, rx) = mpsc::channel(capacity);
    let in_flight = Arc::new(InFlight {
        per_sender,
        counts: DashMap::new(),
    });
    (
        QuotaSender {
            tx,
            in_flight: Arc::clone(&in_flight),
        },
        QuotaReceiver { rx, in_flight },
    )
}

impl<T: Attributed> QuotaSender<T> {
    pub(crate) fn try_send(&self, item: T) -> Result<(), Refused<T>> {
        let from = item.sender();
        if let Some(from) = from {
            if !self.in_flight.acquire(from) {
                return Err(Refused::OverQuota(item));
            }
        }
        self.tx.try_send(item).map_err(|error| {
            if let Some(from) = from {
                self.in_flight.release(from);
            }
            match error {
                mpsc::error::TrySendError::Full(item) => Refused::Full(item),
                mpsc::error::TrySendError::Closed(item) => Refused::Closed(item),
            }
        })
    }
}

impl<T: Attributed> QuotaReceiver<T> {
    pub(crate) async fn recv(&mut self) -> Option<T> {
        let item = self.rx.recv().await?;
        self.released(&item);
        Some(item)
    }

    pub(crate) fn try_recv(&mut self) -> Result<T, mpsc::error::TryRecvError> {
        let item = self.rx.try_recv()?;
        self.released(&item);
        Ok(item)
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.rx.is_closed()
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.rx.len()
    }

    fn released(&self, item: &T) {
        if let Some(from) = item.sender() {
            self.in_flight.release(from);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Item(Option<ParticipantId>);

    impl Attributed for Item {
        fn sender(&self) -> Option<ParticipantId> {
            self.0
        }
    }

    #[test]
    fn one_sender_cannot_fill_the_queue() {
        let (noisy, quiet) = (ParticipantId::random(), ParticipantId::random());
        let (tx, mut rx) = channel(8, 3);
        let refused = (0..10)
            .filter(|_| matches!(tx.try_send(Item(Some(noisy))), Err(Refused::OverQuota(_))))
            .count();
        assert_eq!(refused, 7);
        assert!(tx.try_send(Item(Some(quiet))).is_ok());
        assert!(tx.try_send(Item(None)).is_ok());
        assert_eq!(rx.len(), 5);
        assert_eq!(rx.try_recv().ok().and_then(|i| i.0), Some(noisy));
        assert!(tx.try_send(Item(Some(noisy))).is_ok());
        assert!(matches!(
            tx.try_send(Item(Some(noisy))),
            Err(Refused::OverQuota(_))
        ));
    }

    #[test]
    fn a_full_queue_does_not_consume_quota() {
        let from = ParticipantId::random();
        let (tx, mut rx) = channel(1, 2);
        assert!(tx.try_send(Item(None)).is_ok());
        assert!(matches!(
            tx.try_send(Item(Some(from))),
            Err(Refused::Full(_))
        ));
        assert!(matches!(
            tx.try_send(Item(Some(from))),
            Err(Refused::Full(_))
        ));
        assert!(rx.try_recv().is_ok());
        assert!(tx.try_send(Item(Some(from))).is_ok());
    }
}
