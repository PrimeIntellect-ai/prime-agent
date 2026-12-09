use anyhow::{anyhow, Context, Result};
use pa_types::daemon::DaemonPeerTransportTicket;
use pa_types::platform::transport::connect_transport;
use serde_json::{json, Value};
use tokio::io::AsyncWriteExt;

use crate::framing::{encode_private_frame, PrivateFrameReader, DEFAULT_PRIVATE_FRAME_LIMITS};
use crate::peer::PEER_PURPOSE_WORKER;
use crate::protocol::DaemonResponse;

const DELIVERY_TIMEOUT_MS: u64 = 15_000;

pub(crate) enum PeerDeliveryOutcome {
    Answered(Box<DaemonResponse>),
    NotEstablished,
    Lost,
}

pub(crate) async fn deliver_message_over_peer_transport(
    ticket: &DaemonPeerTransportTicket,
    message: &str,
    sender: &Value,
    delivery_mode: Option<&str>,
) -> PeerDeliveryOutcome {
    let future = deliver_once(ticket, message, sender, delivery_mode);
    match tokio::time::timeout(
        std::time::Duration::from_millis(DELIVERY_TIMEOUT_MS),
        future,
    )
    .await
    {
        Ok(outcome) => outcome,
        Err(_) => PeerDeliveryOutcome::Lost,
    }
}

async fn deliver_once(
    ticket: &DaemonPeerTransportTicket,
    message: &str,
    sender: &Value,
    delivery_mode: Option<&str>,
) -> PeerDeliveryOutcome {
    let Ok(stream) = connect_transport(std::path::Path::new(&ticket.socket_path)).await else {
        return PeerDeliveryOutcome::NotEstablished;
    };
    let (reader, mut writer) = stream.split();
    let mut reader = PrivateFrameReader::new(reader, DEFAULT_PRIVATE_FRAME_LIMITS);
    if read_frame(&mut reader).await.is_err() {
        return PeerDeliveryOutcome::NotEstablished;
    }
    let Ok(auth) = request(
        &mut writer,
        &mut reader,
        "peer_auth",
        &json!({
            "type": "peer_auth",
            "grantId": ticket.grant_id,
            "token": ticket.token,
            "workerInstanceId": ticket.worker_instance_id,
            "purpose": PEER_PURPOSE_WORKER,
        }),
    )
    .await
    else {
        return PeerDeliveryOutcome::NotEstablished;
    };
    if !auth.success {
        return PeerDeliveryOutcome::NotEstablished;
    }
    let mut payload = json!({
        "type": "worker_deliver_message",
        "targetActiveSessionId": ticket.active_session_id,
        "message": message,
        "sender": sender,
    });
    if let Some(mode) = delivery_mode {
        payload["deliveryMode"] = json!(mode);
    }
    match request(&mut writer, &mut reader, "worker_deliver_message", &payload).await {
        Ok(response) => PeerDeliveryOutcome::Answered(Box::new(response)),
        Err(_) => PeerDeliveryOutcome::Lost,
    }
}

async fn request(
    writer: &mut Box<dyn pa_types::platform::transport::AsyncWriteHalf>,
    reader: &mut PrivateFrameReader<Box<dyn pa_types::platform::transport::AsyncReadHalf>>,
    command_type: &str,
    payload: &Value,
) -> Result<DaemonResponse> {
    let request_id = uuid::Uuid::new_v4().to_string();
    let frame = encode_private_frame(
        &json!({
            "kind": "command",
            "requestId": request_id,
            "commandType": command_type,
        }),
        &serde_json::to_vec(payload).context("serialize peer command")?,
        DEFAULT_PRIVATE_FRAME_LIMITS,
    )?;
    writer
        .write_all(&frame)
        .await
        .context("write peer command")?;
    writer.flush().await?;
    loop {
        let frame = read_frame(reader).await?;
        let matches = frame
            .header
            .get("requestId")
            .and_then(Value::as_str)
            .is_some_and(|id| id == request_id)
            && frame.header.get("outboundType").and_then(Value::as_str) == Some("response");
        if matches {
            let response: DaemonResponse =
                serde_json::from_slice(&frame.payload).context("parse peer response")?;
            return Ok(response);
        }
    }
}

async fn read_frame(
    reader: &mut PrivateFrameReader<Box<dyn pa_types::platform::transport::AsyncReadHalf>>,
) -> Result<crate::framing::PrivateFrame> {
    reader
        .read_frame()
        .await?
        .ok_or_else(|| anyhow!("peer worker closed the connection"))
}
