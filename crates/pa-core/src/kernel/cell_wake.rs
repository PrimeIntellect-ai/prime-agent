use std::sync::Arc;

use tokio::sync::watch;

pub type CellWakePending = Arc<dyn Fn() -> bool + Send + Sync>;

pub struct CellWake {
    sender: watch::Sender<u64>,
    pending: Option<CellWakePending>,
}

impl std::fmt::Debug for CellWake {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CellWake")
            .field("pending", &self.pending.is_some())
            .finish_non_exhaustive()
    }
}

impl Clone for CellWake {
    fn clone(&self) -> Self {
        Self {
            sender: self.sender.clone(),
            pending: self.pending.clone(),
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
        }
    }

    #[must_use]
    pub fn with_pending(pending: CellWakePending) -> Self {
        Self {
            sender: watch::channel(0_u64).0,
            pending: Some(pending),
        }
    }

    pub fn request(&self) {
        let next = self.sender.borrow().wrapping_add(1);
        let _ = self.sender.send_replace(next);
    }

    #[must_use]
    pub fn pending(&self) -> Option<CellWakePending> {
        self.pending.clone()
    }

    #[must_use]
    pub fn subscribe(&self) -> CellWakeReceiver {
        let mut receiver = self.sender.subscribe();
        receiver.borrow_and_update();
        CellWakeReceiver { receiver }
    }
}

#[derive(Debug)]
pub struct CellWakeReceiver {
    receiver: watch::Receiver<u64>,
}

impl CellWakeReceiver {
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
