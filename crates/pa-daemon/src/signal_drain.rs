use std::sync::Arc;
#[cfg(unix)]
use tokio::signal::unix::{signal, Signal, SignalKind};

use crate::supervisor::Supervisor;

#[cfg(unix)]
pub(crate) fn install(supervisor: Arc<Supervisor>) -> impl std::future::Future<Output = ()> + Send {
    let mut terminate = match signal(SignalKind::terminate()) {
        Ok(terminate) => Some(terminate),
        Err(error) => {
            supervisor.log_line(&format!(
                "signal drain could not install the SIGTERM handler ({error}); SIGTERM keeps the default disposition"
            ));
            None
        }
    };
    let mut interrupt = match signal(SignalKind::interrupt()) {
        Ok(interrupt) => Some(interrupt),
        Err(error) => {
            supervisor.log_line(&format!(
                "signal drain could not install the SIGINT handler ({error}); SIGINT keeps the default disposition"
            ));
            None
        }
    };
    async move {
        if terminate.is_none() && interrupt.is_none() {
            return;
        }
        loop {
            tokio::select! {
                () = recv_opt(terminate.as_mut()) => {}
                () = recv_opt(interrupt.as_mut()) => {}
            }
            if !supervisor.begin_signal_drain() {
                supervisor
                    .log_line("received shutdown signal while already shutting down; forcing exit");
                std::process::exit(0);
            }
        }
    }
}

#[cfg(unix)]
async fn recv_opt(stream: Option<&mut Signal>) {
    match stream {
        Some(stream) => {
            let _ = stream.recv().await;
        }
        None => std::future::pending::<()>().await,
    }
}

/// A detached Windows supervisor has no unix signal source and no console `ctrl_c` either.
#[cfg(not(unix))]
pub(crate) fn install(
    _supervisor: Arc<Supervisor>,
) -> impl std::future::Future<Output = ()> + Send {
    std::future::pending::<()>()
}
