use std::pin::Pin;

pub type UpdateOutcome = std::result::Result<String, String>;

pub type UpdateRunFuture = Pin<Box<dyn std::future::Future<Output = UpdateOutcome> + Send>>;

pub trait UpdateCommands: Send + Sync {
    fn run_update(&self) -> UpdateRunFuture;
}

#[derive(Clone)]
pub struct UpdateCommandsHandle(pub std::sync::Arc<dyn UpdateCommands>);

impl std::fmt::Debug for UpdateCommandsHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UpdateCommandsHandle").finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct ScriptedUpdate {
        calls: std::sync::atomic::AtomicUsize,
        outcome: UpdateOutcome,
    }

    impl UpdateCommands for ScriptedUpdate {
        fn run_update(&self) -> UpdateRunFuture {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let outcome = self.outcome.clone();
            Box::pin(async move { outcome })
        }
    }

    #[tokio::test]
    async fn the_runner_reports_its_outcome() {
        let success = ScriptedUpdate {
            calls: std::sync::atomic::AtomicUsize::new(0),
            outcome: Ok("9.9.9-continuous.0123456789abcdef".to_string()),
        };
        assert_eq!(
            UpdateCommandsHandle(std::sync::Arc::new(success))
                .0
                .run_update()
                .await,
            Ok("9.9.9-continuous.0123456789abcdef".to_string())
        );
        let failure = ScriptedUpdate {
            calls: std::sync::atomic::AtomicUsize::new(0),
            outcome: Err("the installer exited with code 3".to_string()),
        };
        assert_eq!(
            UpdateCommandsHandle(std::sync::Arc::new(failure))
                .0
                .run_update()
                .await,
            Err("the installer exited with code 3".to_string())
        );
    }
}
