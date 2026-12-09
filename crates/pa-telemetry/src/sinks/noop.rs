use std::pin::Pin;

use crate::event::TelemetryEvent;
use crate::sink::{SinkOutcome, TelemetrySink};

#[derive(Debug, Clone, Copy, Default)]
pub struct NoopSink;

impl TelemetrySink for NoopSink {
    fn send_batch<'a>(
        &'a self,
        _install_id: &'a str,
        _events: Vec<TelemetryEvent>,
    ) -> Pin<Box<dyn std::future::Future<Output = SinkOutcome> + Send + 'a>> {
        Box::pin(std::future::ready(SinkOutcome::Sent))
    }
}
