use std::future::Future;
use std::pin::Pin;

use crate::event::TelemetryEvent;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SinkOutcome {
    Sent,
    Dropped,
}

pub trait TelemetrySink: Send + Sync {
    fn send_batch<'a>(
        &'a self,
        install_id: &'a str,
        events: Vec<TelemetryEvent>,
    ) -> Pin<Box<dyn Future<Output = SinkOutcome> + Send + 'a>>;
}
