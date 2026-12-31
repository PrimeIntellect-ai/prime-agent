use super::super::{
    json, write_frame, write_frame_segments, Arc, Context, DaemonResponse, Result, Value, Worker,
    DEFAULT_PRIVATE_FRAME_LIMITS,
};
use super::frame::ConnectionSink;

impl Worker {
    pub(crate) async fn write_frame(
        &self,
        writer: &Arc<tokio::sync::Mutex<Box<dyn pa_types::platform::transport::AsyncWriteHalf>>>,
        header: &Value,
        payload: &[u8],
    ) -> Result<()> {
        let mut guard = writer.lock().await;
        write_frame(&mut *guard, header, payload, DEFAULT_PRIVATE_FRAME_LIMITS)
            .await
            .context("write private frame")
    }

    /// Write a frame whose payload skips the whole-frame re-buffer; the
    /// response path serializes its payload once, straight to the socket.
    pub(crate) async fn write_frame_segments(
        &self,
        writer: &Arc<tokio::sync::Mutex<Box<dyn pa_types::platform::transport::AsyncWriteHalf>>>,
        header: &Value,
        payload: &[u8],
    ) -> Result<()> {
        let mut guard = writer.lock().await;
        write_frame_segments(&mut *guard, header, payload, DEFAULT_PRIVATE_FRAME_LIMITS)
            .await
            .context("write private frame")
    }

    /// Write one command response. The response is CONSUMED: its trees and
    /// the serialized payload drop before the trim.
    pub(crate) async fn write_response_frame(
        &self,
        sink: &ConnectionSink,
        request_id: &str,
        response: DaemonResponse,
    ) {
        // Flush barrier: every event frame broadcast before this response
        // reaches the writer first, so the response never overtakes the
        // events its command emitted.
        sink.wait_flushed(self.events.current_seq()).await;
        let mut header = json!({
            "kind": "outbound",
            "requestId": request_id,
            "outboundType": "response",
        });
        // The attach family's response header carries the scalars the
        // supervisor's routed bookkeeping reads, so the response PAYLOAD can
        // relay to the client by bytes.
        if matches!(response.command.as_str(), "attach" | "reattach") {
            header["ok"] = json!(response.success);
            if let Some(active_session_id) = response
                .data
                .as_ref()
                .and_then(|data| data.get("activeSessionId"))
                .and_then(Value::as_str)
            {
                header["activeSessionId"] = json!(active_session_id);
            }
        }
        // Serialize from the borrowed trees (no payload clone) and write
        // without re-buffering; the wire bytes match the tree-built line.
        let payload = crate::protocol::response_line_bytes(&response);
        let payload_len = payload.len();
        if let Err(error) = self
            .write_frame_segments(&sink.writer, &header, &payload)
            .await
        {
            eprintln!("pa-daemon worker response write failed: {error:#}");
        }
        // The frame is out and the payload bytes and the response's own trees
        // are freed, so return their freed heap to the OS instead of letting
        // the arenas hold the phase's peak.
        drop(payload);
        drop(response);
        pa_types::memory_release::trim_freed_heap_if_large(payload_len);
    }
}
