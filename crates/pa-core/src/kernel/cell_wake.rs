//! The cell wake: the out-of-band signal that a held turn's wait on a
//! running cell should return early (a user message or inbox arrival
//! interrupted the wait, or the wait budget elapsed). The cell itself is
//! never signalled: it keeps running in the kernel and its completion is
//! routed to the inbox as a notice.

use std::sync::Arc;

use tokio::sync::watch;

/// The level signal behind a wake with a queue behind it: `true` while
/// wakeable input (a user steer, an inbox arrival that is not a bare
/// cell-done) is already pending, so a wait that armed after the arrival
/// still detaches. The predicate reads live state; it performs no IO and
/// never mutates the queue.
pub type CellWakePending = Arc<dyn Fn() -> bool + Send + Sync>;
pub type CellWakeOnInterrupt = Arc<dyn Fn() + Send + Sync>;

/// A shared wake source. [`CellWake::request`] bumps the generation; every
/// receiver created by [`CellWake::subscribe`] fires on the first bump after
/// it subscribed. Requests that happened before a subscription are invisible
/// to it — unless the wake carries a [`CellWake::pending`](CellWake::pending)
/// predicate, which the wait consults after subscribing, so an arrival that
/// landed while the cell was still starting ends its wait at once.
pub struct CellWake {
    sender: watch::Sender<u64>,
    pending: Option<CellWakePending>,
    on_interrupt: Option<CellWakeOnInterrupt>,
}

impl std::fmt::Debug for CellWake {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CellWake")
            .field("pending", &self.pending.is_some())
            .field("on_interrupt", &self.on_interrupt.is_some())
            .finish_non_exhaustive()
    }
}

impl Clone for CellWake {
    /// A handle to the same wake source (requests fire every subscriber of
    /// either handle, and the pending predicate is shared).
    fn clone(&self) -> Self {
        Self {
            sender: self.sender.clone(),
            pending: self.pending.clone(),
            on_interrupt: self.on_interrupt.clone(),
        }
    }
}

impl Default for CellWake {
    fn default() -> Self {
        Self::new()
    }
}

impl CellWake {
    #[must_use]
    pub fn new() -> Self {
        Self {
            sender: watch::channel(0_u64).0,
            pending: None,
            on_interrupt: None,
        }
    }

    /// A wake whose level is the embedding's live pending-input probe (the
    /// daemon worker's steering lane): an arrival that predates a cell's
    /// subscription still ends its wait, and a wake whose input was consumed
    /// or cleared does not detach a later cell.
    #[must_use]
    pub fn with_pending(pending: CellWakePending) -> Self {
        Self {
            sender: watch::channel(0_u64).0,
            pending: Some(pending),
            on_interrupt: None,
        }
    }

    #[must_use]
    pub fn with_pending_and_on_interrupt(
        pending: CellWakePending,
        on_interrupt: CellWakeOnInterrupt,
    ) -> Self {
        Self {
            sender: watch::channel(0_u64).0,
            pending: Some(pending),
            on_interrupt: Some(on_interrupt),
        }
    }

    pub fn notify_interrupted(&self) {
        if let Some(on_interrupt) = &self.on_interrupt {
            on_interrupt();
        }
    }

    /// Request a wake: every live subscription fires once.
    pub fn request(&self) {
        let next = self.sender.borrow().wrapping_add(1);
        let _ = self.sender.send_replace(next);
    }

    /// The level predicate, when the wake carries one: `true` while wakeable
    /// input is pending. `None` keeps the standalone edge-triggered
    /// contract (only requests after a subscription fire it).
    #[must_use]
    pub fn pending(&self) -> Option<CellWakePending> {
        self.pending.clone()
    }

    /// Subscribe a receiver that fires on the next request.
    #[must_use]
    pub fn subscribe(&self) -> CellWakeReceiver {
        let mut receiver = self.sender.subscribe();
        // Mark the current generation seen: only requests after this point
        // fire this subscription.
        receiver.borrow_and_update();
        CellWakeReceiver { receiver }
    }
}

/// One execution's wake subscription.
#[derive(Debug)]
pub struct CellWakeReceiver {
    receiver: watch::Receiver<u64>,
}

impl CellWakeReceiver {
    /// Resolve on the next wake request. Resolves immediately once every
    /// sender is dropped (`watch::changed` errors on a closed channel),
    /// so a dropped wake ends a waiting cell instead of parking it.
    pub async fn awakened(&mut self) {
        let _ = self.receiver.changed().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn a_request_fires_live_subscriptions_once() {
        let wake = CellWake::new();
        let mut receiver = wake.subscribe();
        wake.request();
        tokio::time::timeout(Duration::from_secs(1), receiver.awakened())
            .await
            .expect("a live subscription fires");
        // The bump is consumed once: a second wait needs a second request.
        assert!(
            tokio::time::timeout(Duration::from_millis(50), receiver.awakened())
                .await
                .is_err()
        );
        wake.request();
        tokio::time::timeout(Duration::from_secs(1), receiver.awakened())
            .await
            .expect("the next request fires again");
    }

    #[tokio::test]
    async fn requests_before_a_subscription_are_invisible() {
        let wake = CellWake::new();
        wake.request();
        wake.request();
        let mut receiver = wake.subscribe();
        assert!(
            tokio::time::timeout(Duration::from_millis(50), receiver.awakened())
                .await
                .is_err(),
            "a stale wake never detaches a later cell"
        );
        wake.request();
        tokio::time::timeout(Duration::from_secs(1), receiver.awakened())
            .await
            .expect("a fresh request still fires");
    }
}
