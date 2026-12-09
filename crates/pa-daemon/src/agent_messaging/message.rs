use super::{
    json, row_is_child, row_is_parent, row_is_sibling, row_str, AgentFamilyMember,
    AgentFamilyRelationship, AgentMessageController, AgentMessageDeliveryStatus,
    AgentMessageReceipt, AgentMessageSendInput, Arc, FamilyIdentity, SupervisorLink, Value,
};

pub struct LinkAgentMessageController {
    pub(super) link: Arc<SupervisorLink>,
    pub(super) active_session_id: String,
    pub(super) worker_token: String,
    pub(super) own_summary: Arc<std::sync::Mutex<Option<Value>>>,
    pub(super) children: Option<Arc<crate::rlm_children::SupervisorChildSessions>>,
}

impl LinkAgentMessageController {
    pub fn new(
        link: Arc<SupervisorLink>,
        active_session_id: String,
        worker_token: String,
        own_summary: Arc<std::sync::Mutex<Option<Value>>>,
        children: Option<Arc<crate::rlm_children::SupervisorChildSessions>>,
    ) -> Self {
        LinkAgentMessageController {
            link,
            active_session_id,
            worker_token,
            own_summary,
            children,
        }
    }
}

/// Budget for the peer-ticket request on the supervisor link (the TS
/// `get_direct_worker_transport` window).
const PEER_TICKET_TIMEOUT_MS: u64 = 5_000;

/// The supervisor roster read behind `family()` and `agent_observe.list`.
async fn roster_summaries(
    link: &Arc<crate::supervisor_link::SupervisorLink>,
    worker_token: &str,
) -> anyhow::Result<Vec<Value>> {
    // TS uses the supervisor's pushed in-memory peer roster, not `list` (which refreshes
    // every worker serially): surface the unavailable supervisor, never a false empty family.
    let data = link
        .request_success(
            json!({ "type": "list_agent_peers", "workerToken": worker_token }),
            std::time::Duration::from_secs(5),
        )
        .await?;
    Ok(data
        .get("peers")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default())
}

impl AgentMessageController for LinkAgentMessageController {
    async fn family(&self) -> anyhow::Result<Vec<AgentFamilyMember>> {
        let sessions = roster_summaries(&self.link, &self.worker_token).await?;
        let identity = self.family_identity();
        let mut children = match &self.children {
            Some(children) => children.child_identities().await,
            None => Vec::new(),
        };
        let mut parent_member: Option<AgentFamilyMember> = None;
        let mut siblings: Vec<AgentFamilyMember> = Vec::new();
        let mut child_members: Vec<AgentFamilyMember> = Vec::new();
        for session in sessions {
            let Some(active_session_id) = session
                .get("activeSessionId")
                .or_else(|| session.get("id"))
                .and_then(Value::as_str)
                .map(str::to_string)
            else {
                continue;
            };
            if active_session_id == self.active_session_id {
                continue;
            }
            let session_id = session
                .get("sessionId")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let name = session
                .get("sessionName")
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())
                .map(str::to_string);
            let row_rlm_child_id = row_str(&session, "rlmChildId").map(str::to_string);
            if let Some(position) = children.iter().position(|child| {
                child.active_session_id == active_session_id
                    || row_rlm_child_id
                        .as_deref()
                        .is_some_and(|id| id == child.rlm_child_id)
                    || ((!session_id.is_empty()) && child.session_id.as_deref() == Some(session_id))
            }) {
                let child = children.swap_remove(position);
                let mut member = child_member(&child, name);
                if active_session_id != child.active_session_id {
                    member.id.clone_from(&active_session_id);
                }
                child_members.push(member);
                continue;
            }
            if row_is_parent(&session, &identity) {
                parent_member = Some(AgentFamilyMember {
                    relationship: AgentFamilyRelationship::Parent,
                    id: active_session_id,
                    name,
                    aliases: (!session_id.is_empty())
                        .then(|| session_id.to_string())
                        .into_iter()
                        .collect(),
                });
                continue;
            }
            if row_is_child(&session, &identity) {
                let mut aliases = session
                    .get("rlmChildId")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                    .map(str::to_string)
                    .into_iter()
                    .collect::<Vec<String>>();
                if !session_id.is_empty() {
                    aliases.push(session_id.to_string());
                }
                child_members.push(AgentFamilyMember {
                    relationship: AgentFamilyRelationship::Child,
                    id: active_session_id,
                    name,
                    aliases,
                });
                continue;
            }
            if !row_is_sibling(&session, &identity) {
                continue;
            }
            siblings.push(AgentFamilyMember {
                relationship: AgentFamilyRelationship::Sibling,
                id: active_session_id,
                name,
                aliases: (!session_id.is_empty())
                    .then(|| session_id.to_string())
                    .into_iter()
                    .collect(),
            });
        }
        for child in children {
            let mut member = child_member(&child, None);
            let durable = crate::rlm_children::durable_child_selector(
                child.session_id.as_deref(),
                &child.rlm_child_id,
            );
            member
                .aliases
                .push(std::mem::replace(&mut member.id, durable));
            child_members.push(member);
        }
        // TS `selectAgentFamily` order: parent, siblings by name, then
        // children by name.
        siblings.sort_by(|left, right| left.member_name().cmp(right.member_name()));
        child_members.sort_by(|left, right| left.member_name().cmp(right.member_name()));
        Ok(parent_member
            .into_iter()
            .chain(siblings)
            .chain(child_members)
            .collect())
    }

    async fn send_agent_message(
        &self,
        input: AgentMessageSendInput,
    ) -> anyhow::Result<AgentMessageReceipt> {
        self.send_agent_message_cancellable(input, &never_cancelled)
            .await
    }
}

/// The send probe for the trait's uncancellable route.
fn never_cancelled() -> bool {
    false
}

/// The outcome of the direct-delivery attempt.
enum DirectDelivery {
    /// The target answered with a receipt.
    Delivered(AgentMessageReceipt),
    /// The turn was cancelled before a delivery leg started; nothing was
    /// sent.
    Cancelled,
    /// No direct link could be established; the supervisor route may take
    /// over.
    Unavailable,
    /// The attempt reached the target and is final: the grant burned, so
    /// the error surfaces instead of a fallback.
    Failed(String),
}

impl LinkAgentMessageController {
    /// The cancellation-aware send: the same routes as the trait's
    /// `send_agent_message`, with the turn's cancel probe checked before
    /// every delivery leg. A cancel that lands during the ticket lookup
    /// stops the peer send; one that lands after a refused ticket stops
    /// the supervisor fallback, so a cancelled turn never posts a stale
    /// message through either route.
    ///
    /// # Errors
    ///
    /// Returns an error when the turn is cancelled before a delivery leg
    /// starts, when the target is the sending session, or when the send
    /// itself fails.
    pub async fn send_agent_message_cancellable<F: Fn() -> bool + ?Sized>(
        &self,
        input: AgentMessageSendInput,
        cancelled: &F,
    ) -> anyhow::Result<AgentMessageReceipt> {
        if cancelled() {
            anyhow::bail!("the agent message send was cancelled");
        }
        if input.target == self.active_session_id {
            anyhow::bail!("Agent messaging cannot target the sending session");
        }
        let receipt = match self.deliver_direct(&input, cancelled).await {
            DirectDelivery::Delivered(receipt) => receipt,
            DirectDelivery::Cancelled => {
                anyhow::bail!("the agent message send was cancelled");
            }
            DirectDelivery::Unavailable => {
                if cancelled() {
                    anyhow::bail!("the agent message send was cancelled");
                }
                self.deliver_via_supervisor(input.clone()).await?
            }
            DirectDelivery::Failed(error) => return Err(anyhow::anyhow!(error)),
        };
        Ok(receipt)
    }

    /// Try the direct worker-to-worker path: `Unavailable` only when the
    /// delivery command never reached the target; once sent, the outcome is final.
    async fn deliver_direct<F: Fn() -> bool + ?Sized>(
        &self,
        input: &AgentMessageSendInput,
        cancelled: &F,
    ) -> DirectDelivery {
        let ticket = match self
            .link
            .request_success(
                json!({
                    "type": "get_worker_peer_transport",
                    "workerToken": self.worker_token,
                    "targetActiveSessionId": input.target,
                }),
                std::time::Duration::from_millis(PEER_TICKET_TIMEOUT_MS),
            )
            .await
        {
            Ok(data) => {
                match serde_json::from_value::<pa_types::daemon::DaemonPeerTransportTicket>(data) {
                    Ok(ticket) => ticket,
                    Err(_) => return DirectDelivery::Unavailable,
                }
            }
            Err(_) => return DirectDelivery::Unavailable,
        };
        // The ticket request can wait out its whole timeout. A cancel that
        // lands during it stops the send before the peer leg.
        if cancelled() {
            return DirectDelivery::Cancelled;
        }
        match crate::peer_client::deliver_message_over_peer_transport(
            &ticket,
            &input.message,
            &self.sender_block(),
            input.delivery_mode,
        )
        .await
        {
            crate::peer_client::PeerDeliveryOutcome::NotEstablished => DirectDelivery::Unavailable,
            crate::peer_client::PeerDeliveryOutcome::Lost => DirectDelivery::Failed(
                "Peer delivery to the target session was sent but not acknowledged".to_string(),
            ),
            crate::peer_client::PeerDeliveryOutcome::Answered(response) => {
                let response = *response;
                if !response.success {
                    return DirectDelivery::Failed(
                        response
                            .error
                            .unwrap_or_else(|| "Agent message was not accepted".to_string()),
                    );
                }
                match response
                    .data
                    .as_ref()
                    .and_then(|data| receipt_from_wire(data, input.clone()))
                {
                    Some(receipt) => DirectDelivery::Delivered(receipt),
                    None => DirectDelivery::Failed(
                        "Target session returned an invalid agent-message receipt".to_string(),
                    ),
                }
            }
        }
    }

    /// The supervisor-routed fallback (TS `sendRemoteAgentSessionMessage`).
    async fn deliver_via_supervisor(
        &self,
        input: AgentMessageSendInput,
    ) -> anyhow::Result<AgentMessageReceipt> {
        let data = self
            .link
            .request_success(
                json!({
                    "type": "send_message",
                    "targetActiveSessionId": input.target,
                    "message": input.message,
                    "fromActiveSessionId": self.active_session_id,
                    "agentOrigin": true,
                    "deliveryMode": input.delivery_mode,
                }),
                std::time::Duration::from_secs(30),
            )
            .await?;
        receipt_from_wire(&data, input)
            .ok_or_else(|| anyhow::anyhow!("Supervisor returned an invalid agent-message receipt"))
    }

    fn family_identity(&self) -> FamilyIdentity {
        let summary = self
            .own_summary
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        FamilyIdentity::from_summary(summary.as_ref(), &self.active_session_id)
    }

    fn sender_block(&self) -> Value {
        let summary = self
            .own_summary
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let mut sender = json!({
            "activeSessionId": self.active_session_id,
            "runtimeKind": "top-level",
            "clientId": "agent",
        });
        if let Some(summary) = summary {
            if let Some(session_id) = summary.get("sessionId").filter(|value| !value.is_null()) {
                sender["sessionId"] = session_id.clone();
            }
            if let Some(name) = summary
                .get("sessionName")
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())
            {
                sender["sessionName"] = json!(name);
            }
            if let Some(kind) = summary
                .get("runtimeKind")
                .and_then(Value::as_str)
                .filter(|kind| !kind.is_empty())
            {
                sender["runtimeKind"] = json!(kind);
            }
            for (field, summary_field) in [
                ("parentActiveSessionId", "parentActiveSessionId"),
                ("parentSessionId", "parentSessionId"),
                ("parentSessionPath", "parentSessionPath"),
            ] {
                if let Some(value) = summary
                    .get(summary_field)
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
                {
                    sender[field] = json!(value);
                }
            }
        }
        sender
    }
}

fn child_member(
    child: &crate::rlm_children::RlmChildIdentity,
    name: Option<String>,
) -> AgentFamilyMember {
    let mut aliases = vec![child.rlm_child_id.clone()];
    if let Some(session_id) = &child.session_id {
        if !session_id.is_empty() {
            aliases.push(session_id.clone());
        }
    }
    AgentFamilyMember {
        relationship: AgentFamilyRelationship::Child,
        id: child.active_session_id.clone(),
        name: name.or_else(|| (!child.session_name.is_empty()).then(|| child.session_name.clone())),
        aliases,
    }
}

fn receipt_from_wire(data: &Value, input: AgentMessageSendInput) -> Option<AgentMessageReceipt> {
    let target = data.get("target")?;
    let id = data.get("id")?.as_str()?.to_string();
    let delivery_status = if data.get("deliveryStatus").and_then(Value::as_str) == Some("delivered")
    {
        AgentMessageDeliveryStatus::Delivered
    } else {
        AgentMessageDeliveryStatus::Queued
    };
    let delivery_mode = match data.get("deliveryMode").and_then(Value::as_str) {
        Some("follow_up") => "follow_up",
        _ => "steer",
    };
    Some(AgentMessageReceipt {
        id,
        target: target
            .get("activeSessionId")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .unwrap_or(&input.target)
            .to_string(),
        target_session_id: target
            .get("sessionId")
            .and_then(Value::as_str)
            .map(str::to_string),
        target_session_name: target
            .get("sessionName")
            .and_then(Value::as_str)
            .map(str::to_string),
        target_runtime_kind: target
            .get("runtimeKind")
            .and_then(Value::as_str)
            .map(str::to_string),
        message: input.message,
        delivery_status,
        delivery_mode: Some(delivery_mode),
        receiver_role: input.receiver_role,
        delivered_at: data
            .get("deliveredAt")
            .and_then(Value::as_str)
            .map(str::to_string),
        queued_at: data
            .get("queuedAt")
            .and_then(Value::as_str)
            .map(str::to_string),
    })
}
