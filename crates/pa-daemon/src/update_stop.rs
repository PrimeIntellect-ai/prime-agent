use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use futures::future::join_all;
use pa_types::daemon::UpdateTimeoutBudget;

use crate::registry::ResidentWorker;

pub(crate) const WORKER_REQUEST_TIMEOUT_MS: u64 = 90_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WorkerStopVerdict {
    Stopped,
    Refused,
}

pub(crate) trait WorkerStopTransport {
    fn request_shutdown(
        &self,
        resident: &Arc<ResidentWorker>,
        timeout: Duration,
    ) -> impl std::future::Future<Output = Result<()>> + Send;

    fn wait_exit(
        &self,
        resident: &Arc<ResidentWorker>,
        timeout: Duration,
    ) -> impl std::future::Future<Output = bool> + Send;
}

pub(crate) async fn stop_workers_gracefully<T: WorkerStopTransport + Sync>(
    transport: &T,
    residents: &[Arc<ResidentWorker>],
    budget: &UpdateTimeoutBudget,
) -> Vec<(String, WorkerStopVerdict)> {
    join_all(residents.iter().map(|resident| {
        let resident = Arc::clone(resident);
        async move {
            let verdict = stop_one(transport, &resident, budget).await;
            (resident.worker_id.clone(), verdict)
        }
    }))
    .await
}

async fn stop_one<T: WorkerStopTransport + Sync>(
    transport: &T,
    resident: &Arc<ResidentWorker>,
    budget: &UpdateTimeoutBudget,
) -> WorkerStopVerdict {
    let request_budget = Duration::from_millis(budget.worker_stop_ms);
    if transport
        .request_shutdown(resident, request_budget)
        .await
        .is_err()
    {
        return WorkerStopVerdict::Refused;
    }
    let exit_budget = Duration::from_millis(budget.worker_stop_extension_ms);
    if transport.wait_exit(resident, exit_budget).await {
        WorkerStopVerdict::Stopped
    } else {
        WorkerStopVerdict::Refused
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;
    use serde_json::Map;

    #[derive(Default)]
    struct FakeWorkers {
        acks: Mutex<Vec<bool>>,
        exits: Mutex<Vec<bool>>,
        request_budgets_ns: Mutex<Vec<u64>>,
        exit_budgets_ns: Mutex<Vec<u64>>,
    }

    impl WorkerStopTransport for Arc<FakeWorkers> {
        fn request_shutdown(
            &self,
            _resident: &Arc<ResidentWorker>,
            timeout: Duration,
        ) -> impl std::future::Future<Output = Result<()>> + Send {
            self.request_budgets_ns
                .lock()
                .unwrap()
                .push(timeout.as_nanos() as u64);
            let ack = *self.acks.lock().unwrap().last().unwrap_or(&false);
            async move {
                if ack {
                    Ok(())
                } else {
                    Err(anyhow::anyhow!("Session worker timed out"))
                }
            }
        }

        fn wait_exit(
            &self,
            _resident: &Arc<ResidentWorker>,
            timeout: Duration,
        ) -> impl std::future::Future<Output = bool> + Send {
            self.exit_budgets_ns
                .lock()
                .unwrap()
                .push(timeout.as_nanos() as u64);
            let exit = *self.exits.lock().unwrap().last().unwrap_or(&false);
            async move { exit }
        }
    }

    fn resident(name: &str) -> Arc<ResidentWorker> {
        let descriptor = pa_types::daemon::DaemonWorkerDescriptor {
            version: 2,
            worker_id: name.to_string(),
            pid: 0,
            process_start_id: None,
            socket_path: "/tmp/w.sock".into(),
            recovery_journal_path: "/tmp/w.jsonl".into(),
            orphan_process_journal_path: None,
            supervisor_socket_path: "/tmp/s.sock".into(),
            authentication_token: "t".into(),
            worker_instance_id: None,
            root_active_session_id: name.to_string(),
            owner_client_id: None,
            root_session_id: None,
            session_file: None,
            session_dir: None,
            telemetry_disabled: None,
            created_at: String::new(),
            updated_at: String::new(),
            lifecycle: pa_types::daemon::DaemonWorkerLifecycle::Ready,
            create_command: pa_types::daemon::DurableDaemonCreateCommand {
                session_path: None,
                no_session: None,
                rest: Map::default(),
            },
            consecutive_failures: 0,
            stop_requested_at: None,
            archive_on_stop: None,
            last_failure_at: None,
            last_error: None,
            rest: Map::default(),
        };
        crate::registry::ResidentWorker::new(
            name.to_string(),
            descriptor,
            std::path::PathBuf::from("/tmp/descriptor.json"),
        )
    }

    fn budget() -> UpdateTimeoutBudget {
        UpdateTimeoutBudget {
            worker_stop_ms: 30_000,
            worker_stop_extension_ms: 30_000,
            ..UpdateTimeoutBudget::default()
        }
    }

    #[tokio::test]
    async fn stopped_and_refused_verdicts_carry_the_spec_budgets() {
        let fake = Arc::new(FakeWorkers {
            acks: Mutex::new(vec![true, true, false]),
            exits: Mutex::new(vec![true, false, false]),
            ..FakeWorkers::default()
        });
        for (expected, ack, exit) in [
            (WorkerStopVerdict::Stopped, true, true),
            (WorkerStopVerdict::Refused, true, false),
            (WorkerStopVerdict::Refused, false, false),
        ] {
            *fake.acks.lock().unwrap() = vec![ack];
            *fake.exits.lock().unwrap() = vec![exit];
            fake.request_budgets_ns.lock().unwrap().clear();
            fake.exit_budgets_ns.lock().unwrap().clear();
            let verdicts = stop_workers_gracefully(&fake, &[resident("w")], &budget()).await;
            assert_eq!(verdicts.len(), 1);
            assert_eq!(verdicts[0].1, expected, "ack={ack} exit={exit}");
            assert_eq!(
                fake.request_budgets_ns.lock().unwrap().last(),
                Some(&30_000_000_000)
            );
            if ack {
                assert_eq!(
                    fake.exit_budgets_ns.lock().unwrap().last(),
                    Some(&30_000_000_000)
                );
            } else {
                assert_eq!(fake.exit_budgets_ns.lock().unwrap().len(), 0);
            }
        }
    }

    #[tokio::test]
    async fn no_ack_means_no_kill_and_the_verdict_names_the_worker() {
        let fake = Arc::new(FakeWorkers {
            acks: Mutex::new(vec![false]),
            exits: Mutex::new(vec![false]),
            ..FakeWorkers::default()
        });
        let residents = vec![resident("never-acks"), resident("never-acks-2")];
        *fake.acks.lock().unwrap() = vec![false, false];
        let verdicts = stop_workers_gracefully(&fake, &residents, &budget()).await;
        assert_eq!(
            verdicts,
            vec![
                ("never-acks".to_string(), WorkerStopVerdict::Refused),
                ("never-acks-2".to_string(), WorkerStopVerdict::Refused),
            ]
        );
    }

    #[test]
    fn ts_worker_request_timeout_parity() {
        assert_eq!(WORKER_REQUEST_TIMEOUT_MS, 90_000);
    }
}
