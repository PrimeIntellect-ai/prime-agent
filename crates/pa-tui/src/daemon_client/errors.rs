use anyhow::Result;
use pa_types::daemon::{
    DaemonCommand, DaemonErrorInfo, DaemonResponse, KERNEL_NOT_RUNNING_MESSAGE,
};
use serde_json::Value;
pub(super) enum DirectRequestError {
    NotSent,
    Wait(anyhow::Error),
}

#[derive(Debug, PartialEq)]
pub struct RequestRejected {
    pub command: String,
    pub message: String,
    pub error_info: Option<DaemonErrorInfo>,
}

impl std::fmt::Display for RequestRejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the daemon rejected the {} request: {}",
            self.command, self.message
        )
    }
}

impl std::error::Error for RequestRejected {}

#[must_use]
pub fn is_daemon_rejection(error: &anyhow::Error) -> bool {
    error
        .chain()
        .any(|cause| cause.downcast_ref::<RequestRejected>().is_some())
}

#[must_use]
pub fn is_update_restarting_rejection(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<RequestRejected>()
            .is_some_and(|rejected| {
                matches!(
                    &rejected.error_info,
                    Some(pa_types::daemon::DaemonErrorInfo::UpdateRestarting)
                ) || rejected.message == pa_types::daemon::UPDATE_RESTART_PREPARING_MESSAGE
            })
    })
}

#[must_use]
pub fn is_daemon_timeout(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .to_string()
            .to_lowercase()
            .starts_with("timed out after")
    })
}

#[must_use]
pub fn is_daemon_unreachable(error: &anyhow::Error) -> bool {
    is_daemon_timeout(error)
        || error.chain().any(|cause| {
            let cause = cause.to_string().to_lowercase();
            cause.contains("daemon connection")
                || cause.contains("prime agent daemon closed")
                || cause.contains("direct session connection closed")
                || cause.contains("the session connection closed")
        })
}

#[must_use]
pub fn is_kernel_not_running(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<RequestRejected>()
            .is_some_and(|rejected| rejected.message == KERNEL_NOT_RUNNING_MESSAGE)
    })
}

pub(super) fn response_data_or_error(name: &str, response: DaemonResponse) -> Result<Value> {
    if !response.success {
        let message = response
            .error
            .unwrap_or_else(|| "unknown error".to_string());
        return Err(anyhow::Error::new(RequestRejected {
            command: name.to_string(),
            message,
            error_info: response.error_info,
        }));
    }
    Ok(response.data.unwrap_or(Value::Null))
}

#[must_use]
pub fn rejected_provider_unauthenticated(error: &anyhow::Error) -> Option<String> {
    error
        .chain()
        .filter_map(|cause| cause.downcast_ref::<RequestRejected>())
        .find_map(|rejected| match &rejected.error_info {
            Some(DaemonErrorInfo::ModelProviderUnauthenticated { provider }) => {
                Some(provider.clone())
            }
            _ => None,
        })
}

pub(super) fn command_type_debug(command: &DaemonCommand) -> String {
    serde_json::to_value(command)
        .ok()
        .and_then(|value| value.get("type").cloned())
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_else(|| "command".to_string())
}
