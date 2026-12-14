//! `ConnectRPC` client for the sandboxd `command_session` service (VM
//! sandboxes only), spoken over the sandbox gateway's authenticated
//! `/{user_ns}/{job_id}` path with the sandbox-bound gateway token.
//!
//! This is the raw process API the cloud-delegation plan needs, not a
//! subprocess wrapper: a Start with a caller-supplied session UUID is
//! create-or-attach (re-issuing the identical request attaches to the
//! session or replays its retained end event — never a second process),
//! so a caller can confirm a resident launch and then
//! [`CommandSessionStream::release`] the transport without terminating
//! the process it started. There is no `close()` that signals: the only
//! ways to affect the process are the explicit SendInput/SendSignal RPCs.
//!
//! Wire contract (verified against platform source, sandboxd process
//! service and the sandbox gateway):
//! - unary RPCs (SendInput/SendSignal): `POST
//!   {gateway}/{ns}/{job}/command_session.CommandSession/{Method}`,
//!   request body `application/proto`, response body the empty response
//!   message;
//! - the server-streaming Start RPC: request body one enveloped frame
//!   (`application/connect+proto`), response frames of `StartResponse`
//!   events, terminated by an end-of-stream JSON frame;
//! - errors: Connect JSON bodies (`{"code","message"}`) win;
//!   gateway-shaped bodies (`{"error","message"}`) and bare statuses fall
//!   back to an HTTP-status map. 401/unauthenticated re-auths exactly once
//!   per operation;
//! - `Connect-Timeout-Ms` on Start also bounds the remote process
//!   (sandboxd reads it as the process deadline, and reads `0` as an
//!   already expired one: omit the header for no deadline). A re-issued
//!   Start does not extend the deadline the first Start set;
//! - `Keepalive-Ping-Interval` (seconds) paces sandboxd's keepalive
//!   events, which keep long-lived attachment streams from being reaped
//!   as idle.
//!
//! Safety contract (TS parity): the gateway token never appears in URLs,
//! error messages, or previews; every frame and body is bounded; oversize
//! frames abort the stream; responses are strictly decoded (malformed
//! input is a typed `invalid_response`, never a silent default); control
//! RPCs resend byte-identical requests across retries, and input and
//! signal UUIDs make duplicates at-most-once on the server.
//!
//! The stream half — the live event pump and the release path — lives in [`crate::vm_stream`]; the pure wire
//! helpers live in [`crate::vm_wire`]. A reviewed deviation from the TS
//! module: [`CommandSessionClient::start`] resolves once the start event
//! arrives (the pid is on the stream) and the consumer never re-receives
//! that event (see `vm_stream` for the rationale). A fault ends the
//! stream instead of re-issuing the Start or reattaching: output produced
//! in between would be lost without a signal, so the caller decides.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use uuid::Uuid;

use crate::command_session::{
    encode_send_input_request, encode_send_signal_request, encode_start_request, StartRequest,
    VmSignal,
};
use crate::gateway::{GatewayAuth, GatewayOptions};
use crate::proto::{ProtoError, ProtoErrorKind};
use crate::transport::{SandboxTransport, TransportRequest};
use crate::types::Method;
use crate::vm_error::{CommandSessionError, CommandSessionErrorCode};
use crate::vm_stream::{await_started, spawn_stream, CommandSessionStream, PumpConfig};
use crate::vm_wire::{
    decode_empty_message, error_from_status_body, is_media_type, read_error_preview, rpc_url,
    unary_headers,
};

/// Input write bound (the platform's documented process-input cap, TS
/// `MAX_PROCESS_INPUT_BYTES`).
pub const MAX_PROCESS_INPUT_BYTES: usize = 1024 * 1024;

/// Default hard cap on a single streaming frame (TS
/// `DEFAULT_EVENT_FRAME_MAX_BYTES` = 4 MiB).
pub const DEFAULT_EVENT_FRAME_MAX_BYTES: usize = 4 * 1024 * 1024;

/// Default `SendInput` deadline (TS `DEFAULT_SEND_INPUT_TIMEOUT_MS`).
pub const DEFAULT_SEND_INPUT_TIMEOUT: Duration = Duration::from_secs(30);

/// Default `SendSignal` deadline (TS `DEFAULT_SEND_SIGNAL_TIMEOUT_MS`).
pub const DEFAULT_SEND_SIGNAL_TIMEOUT: Duration = Duration::from_secs(10);

/// Unary control retry budget (TS `DEFAULT_UNARY_ATTEMPTS`).
pub const DEFAULT_UNARY_ATTEMPTS: u32 = 3;

/// Default exponential retry backoff base (TS
/// `DEFAULT_UNARY_RETRY_BASE_DELAY_MS`).
pub const DEFAULT_UNARY_RETRY_BASE_DELAY: Duration = Duration::from_millis(500);

/// In-memory event backlog bound (TS `DEFAULT_MAX_PENDING_EVENTS`); the
/// stream stops reading the wire when the consumer is this many events
/// behind.
pub const DEFAULT_MAX_PENDING_EVENTS: usize = 1024;

/// The `Keepalive-Ping-Interval` sent on streams: sandboxd's own default
/// cadence (TS `DEFAULT_KEEPALIVE_INTERVAL_SECONDS`).
pub const DEFAULT_KEEPALIVE_INTERVAL_SECONDS: u32 = 90;

/// Cap on a unary proto response body (TS `MAX_UNARY_BODY_BYTES`).
pub const MAX_UNARY_BODY_BYTES: usize = 1024 * 1024;

/// The sandbox-bound gateway credentials the client needs, resolved per
/// operation from an injected source.
pub trait GatewayAuthSource: Send + Sync {
    /// Current (cached) sandbox auth.
    fn get_auth(&self) -> impl Future<Output = Result<GatewayAuth, CommandSessionError>> + Send;

    /// Force-refresh on 401/unauthenticated; defaults to
    /// [`GatewayAuthSource::get_auth`].
    fn refresh_auth(
        &self,
    ) -> impl Future<Output = Result<GatewayAuth, CommandSessionError>> + Send {
        self.get_auth()
    }
}

/// Start options ([`CommandSessionClient::start`]).
#[derive(Debug, Clone, Default)]
pub struct StartOptions {
    /// `Connect-Timeout-Ms` on Start: sandboxd kills the process at this
    /// deadline (the attachment aborts at it too). `None` sends no header:
    /// the only no-deadline form, since sandboxd reads `0` as a deadline
    /// that already passed. A re-issued Start does not extend the
    /// deadline the first Start set. Unary control RPCs never set the
    /// process deadline; sandboxd reads the header as one only in Start.
    pub connect_timeout_ms: Option<u64>,
    /// In-memory event backlog bound; default `DEFAULT_MAX_PENDING_EVENTS`.
    pub max_pending_events: Option<usize>,
    /// Optional per-stream cap on a single event frame; clamped to
    /// `DEFAULT_EVENT_FRAME_MAX_BYTES`.
    pub max_event_frame_bytes: Option<usize>,
    /// Optional cumulative stdout byte budget enforced before decoded
    /// stdout events enter the channel.
    pub max_stdout_bytes: Option<usize>,
}

/// Unary control options.
#[derive(Debug, Clone, Default)]
pub struct ControlOptions {
    /// Client deadline for the control RPC.
    pub connect_timeout_ms: Option<Duration>,
}

/// `SendInput` options.
#[derive(Debug, Clone, Default)]
pub struct SendInputOptions {
    /// Unary control options.
    pub control: ControlOptions,
    /// At-most-once key for this write; generated when omitted. A retried
    /// attempt resends it byte-identically, and the server acknowledges a
    /// duplicate without writing again.
    pub input_uuid: Option<String>,
}

/// `SendSignal` options.
#[derive(Debug, Clone, Default)]
pub struct SendSignalOptions {
    /// Unary control options.
    pub control: ControlOptions,
    /// At-most-once key for this delivery; generated when omitted.
    pub signal_uuid: Option<String>,
}

/// The client for the sandboxd command-session service of one sandbox.
/// One client may hold many concurrent process streams; each stream owns
/// its own HTTP request/connection because a live session occupies it
/// for the session's lifetime (the gateway caps concurrent streams per
/// connection).
#[derive(Debug)]
pub struct CommandSessionClient<T, A>
where
    T: SandboxTransport,
    A: GatewayAuthSource,
{
    inner: Arc<ClientInner<T, A>>,
}

#[derive(Debug)]
pub(crate) struct ClientInner<T, A> {
    pub(crate) transport: T,
    pub(crate) auth: A,
}

impl<A: GatewayAuthSource + 'static>
    CommandSessionClient<crate::transport::ReqwestSandboxTransport, A>
{
    /// The production client with the reqwest transport.
    pub fn new(auth: A) -> Self {
        Self::with_transport(crate::transport::ReqwestSandboxTransport::new(), auth)
    }
}

impl<T, A> CommandSessionClient<T, A>
where
    T: SandboxTransport + 'static,
    A: GatewayAuthSource + 'static,
{
    /// A client over an injected transport.
    pub fn with_transport(transport: T, auth: A) -> Self {
        Self {
            inner: Arc::new(ClientInner { transport, auth }),
        }
    }

    /// Start (or attach to) a process. Resolves once the start event
    /// confirms the session, making it the resident-launch primitive:
    /// call [`CommandSessionStream::release`] right after to leave the
    /// process running. A fault ends the stream, before the start event
    /// too: a faulted Start may have spawned the process, so a retry is
    /// the caller's (the same session key attaches). The wait for the
    /// start event has no deadline of its own: callers bound the call.
    ///
    /// # Errors
    ///
    /// Returns [`CommandSessionErrorCode::InvalidRequest`] for an invalid
    /// request; the typed fault when the first start event never arrives
    /// (a stream fault, the stream released, or a definitive protocol
    /// answer).
    pub async fn start(
        &self,
        request: &StartRequest,
        options: StartOptions,
    ) -> Result<CommandSessionStream, CommandSessionError> {
        let max_pending_events = options
            .max_pending_events
            .unwrap_or(DEFAULT_MAX_PENDING_EVENTS);
        if max_pending_events == 0 {
            return Err(CommandSessionError::invalid_request(
                "maxPendingEvents must be a positive integer",
            ));
        }
        let max_event_frame_bytes = match options.max_event_frame_bytes {
            Some(0) => {
                return Err(CommandSessionError::invalid_request(
                    "maxEventFrameBytes must be a positive integer",
                ));
            }
            Some(limit) => limit.min(DEFAULT_EVENT_FRAME_MAX_BYTES),
            None => DEFAULT_EVENT_FRAME_MAX_BYTES,
        };
        let start_bytes = self.encode_request("Start", || encode_start_request(request))?;
        let stream = spawn_stream(
            Arc::clone(&self.inner),
            PumpConfig {
                start_bytes,
                connect_timeout_ms: options.connect_timeout_ms,
                max_event_frame_bytes,
                max_stdout_bytes: options.max_stdout_bytes,
            },
            max_pending_events,
        );
        // TS `await stream.started`; dropping the stream releases it.
        await_started(stream).await
    }

    /// Write bytes to the process's stdin. Retries transient
    /// faults with the same input UUID, so a duplicate application is
    /// acknowledged by the server without writing again.
    ///
    /// # Errors
    ///
    /// Returns [`CommandSessionErrorCode::InvalidRequest`] for empty input
    /// or a non-UUID key, [`CommandSessionErrorCode::TooLarge`] over
    /// [`MAX_PROCESS_INPUT_BYTES`], and the typed fault otherwise.
    pub async fn send_input(
        &self,
        session_uuid: &str,
        data: &[u8],
        options: SendInputOptions,
    ) -> Result<(), CommandSessionError> {
        if data.is_empty() {
            return Err(CommandSessionError::invalid_request(
                "sendInput data must not be empty",
            ));
        }
        if data.len() > MAX_PROCESS_INPUT_BYTES {
            return Err(CommandSessionError::too_large(format!(
                "sendInput data exceeds the {MAX_PROCESS_INPUT_BYTES} byte limit"
            )));
        }
        let input_uuid = options
            .input_uuid
            .unwrap_or_else(|| Uuid::new_v4().to_string());
        let request_bytes = self.encode_request("SendInput", || {
            encode_send_input_request(session_uuid, data, &input_uuid)
        })?;
        let timeout = options
            .control
            .connect_timeout_ms
            .unwrap_or(DEFAULT_SEND_INPUT_TIMEOUT);
        self.unary_with_retry("SendInput", request_bytes, timeout)
            .await
    }

    /// Deliver `signal` to the session.
    ///
    /// # Errors
    ///
    /// Returns the typed fault when the delivery fails after its retry
    /// budget.
    pub async fn send_signal(
        &self,
        session_uuid: &str,
        signal: VmSignal,
        options: SendSignalOptions,
    ) -> Result<(), CommandSessionError> {
        let signal_uuid = options
            .signal_uuid
            .unwrap_or_else(|| Uuid::new_v4().to_string());
        let request_bytes = self.encode_request("SendSignal", || {
            encode_send_signal_request(session_uuid, signal, &signal_uuid)
        })?;
        let timeout = options
            .control
            .connect_timeout_ms
            .unwrap_or(DEFAULT_SEND_SIGNAL_TIMEOUT);
        self.unary_with_retry("SendSignal", request_bytes, timeout)
            .await
    }

    // --- internals ---

    fn encode_request(
        &self,
        method: &'static str,
        encode: impl FnOnce() -> Result<Vec<u8>, ProtoError>,
    ) -> Result<Vec<u8>, CommandSessionError> {
        let _ = self;
        encode_request(method, encode)
    }
}

/// Encode one RPC request, mapping codec failures onto the typed client
/// error (TS `encodeRequest`).
fn encode_request(
    method: &'static str,
    encode: impl FnOnce() -> Result<Vec<u8>, ProtoError>,
) -> Result<Vec<u8>, CommandSessionError> {
    encode().map_err(|error| match error.kind() {
        ProtoErrorKind::OversizeFrame => CommandSessionError::too_large(error.to_string()),
        ProtoErrorKind::InvalidInput => CommandSessionError::invalid_request(format!(
            "{method} request encoding failed: {error}"
        )),
        ProtoErrorKind::InvalidWire => CommandSessionError::invalid_response(format!(
            "{method} request encoding failed: {error}"
        )),
    })
}

impl<T, A> CommandSessionClient<T, A>
where
    T: SandboxTransport + 'static,
    A: GatewayAuthSource + 'static,
{
    async fn unary_with_retry(
        &self,
        method: &'static str,
        request_bytes: Vec<u8>,
        timeout: Duration,
    ) -> Result<(), CommandSessionError> {
        // TS parity: an explicitly supplied control-RPC deadline must be
        // positive.
        if timeout.is_zero() {
            return Err(CommandSessionError::invalid_request(
                "connectTimeoutMs must be a positive duration",
            ));
        }
        let mut attempt = 0;
        loop {
            attempt += 1;
            // The deadline covers the whole attempt: the transport bounds only
            // the response head, and a stalled body must not hang the call.
            let outcome =
                tokio::time::timeout(timeout, self.unary(method, &request_bytes, timeout))
                    .await
                    .unwrap_or_else(|_| {
                        Err(CommandSessionError::timeout(format!(
                            "Command session {method} timed out"
                        )))
                    });
            match outcome {
                Ok(()) => return Ok(()),
                Err(error) => {
                    if attempt >= DEFAULT_UNARY_ATTEMPTS || !error.is_transient_control_fault() {
                        return Err(error);
                    }
                    let backoff =
                        DEFAULT_UNARY_RETRY_BASE_DELAY.saturating_mul(1 << (attempt - 1).min(30));
                    tokio::time::sleep(backoff).await;
                }
            }
        }
    }

    /// One unary control RPC: open (auth-refreshing), strict media-type
    /// check, bounded body read, empty-message validation.
    async fn unary(
        &self,
        method: &'static str,
        request_bytes: &[u8],
        timeout: Duration,
    ) -> Result<(), CommandSessionError> {
        with_auth_retry_on(&self.inner, method, false, |auth| {
            let inner = &self.inner;
            async move {
                let url = rpc_url(&auth, method);
                let request = TransportRequest {
                    method: Method::Post,
                    headers: unary_headers(&auth, timeout),
                    url: url.clone(),
                    body: Some(request_bytes.to_vec()),
                    timeout: Some(timeout),
                };
                let mut response =
                    inner
                        .transport
                        .execute_streaming(request)
                        .await
                        .map_err(|error| {
                            CommandSessionError::from_sandbox_error(&error).with_context(
                                method,
                                url.clone(),
                                error.status(),
                                None,
                            )
                        })?;
                if !(200..300).contains(&response.status) {
                    let text = read_error_preview(&mut response.body).await;
                    return Err(error_from_status_body(
                        response.status,
                        &text,
                        method,
                        &url,
                        &auth,
                    ));
                }
                if !is_media_type(response.header("content-type"), "application/proto") {
                    return Err(CommandSessionError::invalid_response(format!(
                        "Command session {method} must respond application/proto"
                    ))
                    .with_context(
                        method,
                        url.clone(),
                        Some(response.status),
                        None,
                    ));
                }
                let mut body = Vec::new();
                while let Some(chunk) = response.body.next_chunk().await.map_err(|error| {
                    CommandSessionError::from_sandbox_error(&error).with_context(
                        method,
                        url.clone(),
                        None,
                        None,
                    )
                })? {
                    if body.len() + chunk.len() > MAX_UNARY_BODY_BYTES {
                        return Err(CommandSessionError::too_large(format!(
                            "Command session {method} response exceeds the unary body limit"
                        ))
                        .with_context(
                            method,
                            url.clone(),
                            Some(response.status),
                            None,
                        ));
                    }
                    body.extend_from_slice(&chunk);
                }
                if !body.is_empty() {
                    decode_empty_message(&body).map_err(|error| {
                        CommandSessionError::invalid_response(error.to_string()).with_context(
                            method,
                            url.clone(),
                            Some(response.status),
                            None,
                        )
                    })?;
                }
                Ok(())
            }
        })
        .await
    }
}

/// Resolve auth, run `op`, and retry exactly once with a refreshed auth
/// when the operation fails `unauthenticated` (TS `withAuthRetry`).
/// `refresh_first` starts from a refreshed auth (the stream already saw
/// its credentials refused) and then does not retry.
pub(crate) async fn with_auth_retry_on<T, A, R, Fut>(
    inner: &ClientInner<T, A>,
    method: &'static str,
    refresh_first: bool,
    op: impl Fn(GatewayAuth) -> Fut,
) -> Result<R, CommandSessionError>
where
    T: SandboxTransport,
    A: GatewayAuthSource,
    Fut: Future<Output = Result<R, CommandSessionError>> + Send,
{
    let mut refreshed = refresh_first;
    loop {
        let auth = if refreshed {
            inner.auth.refresh_auth().await
        } else {
            inner.auth.get_auth().await
        };
        let auth = match auth {
            Ok(auth) if !auth.token.is_empty() => auth,
            Ok(_) => {
                return Err(CommandSessionError::invalid_response(if refreshed {
                    "refreshAuth returned no usable gateway auth"
                } else {
                    "getAuth returned no usable gateway auth"
                })
                .with_context(method, "", None, None));
            }
            Err(error) => return Err(error),
        };
        match op(auth).await {
            Ok(value) => return Ok(value),
            Err(error) => {
                if !refreshed && error.code() == CommandSessionErrorCode::Unauthenticated {
                    refreshed = true;
                    continue;
                }
                return Err(error);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// The platform-backed auth source
// ---------------------------------------------------------------------------

/// A [`GatewayAuthSource`] over the platform auth endpoint that caches
/// one sandbox's gateway credentials: the first resolution fetches them,
/// later ones reuse them, and a call the gateway answers
/// `unauthenticated` (an expired token) refreshes them. Share one source
/// per sandbox so every call for it reuses the cached credentials.
pub struct PlatformGatewayAuthSource<T: SandboxTransport> {
    client: Arc<crate::client::PrimeSandboxClient<T>>,
    sandbox_id: String,
    cached: std::sync::Mutex<Option<GatewayAuth>>,
}

impl<T: SandboxTransport> PlatformGatewayAuthSource<T> {
    /// Build the source for one sandbox's credentials.
    ///
    /// # Errors
    ///
    /// Returns [`crate::SandboxErrorCode::InvalidRequest`] for a
    /// malformed sandbox id.
    pub fn new(
        client: Arc<crate::client::PrimeSandboxClient<T>>,
        sandbox_id: impl Into<String>,
    ) -> Result<Self, crate::SandboxError> {
        let sandbox_id = sandbox_id.into();
        crate::wire::assert_sandbox_id(&sandbox_id)?;
        Ok(Self {
            client,
            sandbox_id,
            cached: std::sync::Mutex::new(None),
        })
    }

    fn cached(&self) -> std::sync::MutexGuard<'_, Option<GatewayAuth>> {
        self.cached
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl<T: SandboxTransport> GatewayAuthSource for PlatformGatewayAuthSource<T> {
    async fn get_auth(&self) -> Result<GatewayAuth, CommandSessionError> {
        let cached = self.cached().clone();
        match cached {
            Some(auth) => Ok(auth),
            None => self.refresh_auth().await,
        }
    }

    async fn refresh_auth(&self) -> Result<GatewayAuth, CommandSessionError> {
        let auth = self
            .client
            .get_sandbox_auth(&self.sandbox_id, &GatewayOptions::default())
            .await
            .map_err(|error| CommandSessionError::from_sandbox_error(&error))?;
        *self.cached() = Some(auth.clone());
        Ok(auth)
    }
}
