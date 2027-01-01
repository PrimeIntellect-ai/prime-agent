use crate::session_ui::UpdateNote;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum UpdateProgress {
    Idle,
    Installing,
    RestartingLocal,
    RestartingExternal,
    ReconnectingLocal,
    ReconnectingExternal,
    AwaitingLocalResult,
    SettledBeforeReconnect(UpdateNote),
}

#[derive(Debug)]
pub(crate) enum UpdateProgressEvent {
    Start,
    DaemonClosing,
    Reconnecting,
    Reattached,
    Outcome(UpdateNote),
    RecoveryExpired,
}

pub(crate) struct UpdateProgressTransition {
    pub(crate) changed: bool,
    pub(crate) settled: Option<UpdateNote>,
    pub(crate) next: UpdateProgress,
}

impl UpdateProgress {
    pub(crate) fn transition(
        self,
        event: UpdateProgressEvent,
    ) -> anyhow::Result<UpdateProgressTransition> {
        use UpdateProgress as State;
        use UpdateProgressEvent as Event;

        let previous = self.clone();
        let (next, settled) = match (self, event) {
            (State::Idle, Event::Start) => (State::Installing, None),
            (State::Idle, Event::DaemonClosing) => (State::RestartingExternal, None),
            (State::Installing | State::AwaitingLocalResult, Event::DaemonClosing) => {
                (State::RestartingLocal, None)
            }
            (
                state @ (State::RestartingLocal | State::RestartingExternal),
                Event::DaemonClosing,
            )
            | (
                state @ (State::ReconnectingLocal
                | State::ReconnectingExternal
                | State::SettledBeforeReconnect(_)),
                Event::DaemonClosing | Event::Reconnecting,
            ) => (state, None),
            (State::RestartingLocal, Event::Reconnecting) => (State::ReconnectingLocal, None),
            (State::RestartingExternal, Event::Reconnecting) => (State::ReconnectingExternal, None),
            (State::Installing | State::AwaitingLocalResult, Event::Outcome(outcome))
            | (
                State::SettledBeforeReconnect(outcome),
                Event::Reattached | Event::RecoveryExpired,
            ) => (State::Idle, Some(outcome)),
            (State::RestartingLocal | State::ReconnectingLocal, Event::Outcome(outcome)) => {
                (State::SettledBeforeReconnect(outcome), None)
            }
            (
                State::RestartingLocal | State::ReconnectingLocal,
                Event::Reattached | Event::RecoveryExpired,
            ) => (State::AwaitingLocalResult, None),
            (
                State::RestartingExternal | State::ReconnectingExternal,
                Event::Reattached | Event::RecoveryExpired,
            ) => (State::Idle, None),
            (state, event) => {
                anyhow::bail!("invalid update progress transition: {state:?} + {event:?}")
            }
        };
        Ok(UpdateProgressTransition {
            changed: previous != next,
            settled,
            next,
        })
    }

    pub(crate) fn message(&self) -> Option<&'static str> {
        match self {
            Self::Idle | Self::AwaitingLocalResult => None,
            Self::Installing => Some("Updating Prime Agent — downloading and installing…"),
            Self::RestartingLocal | Self::RestartingExternal => {
                Some("Updating Prime Agent — restarting daemon…")
            }
            Self::ReconnectingLocal
            | Self::ReconnectingExternal
            | Self::SettledBeforeReconnect(_) => Some("Updating Prime Agent — reconnecting…"),
        }
    }

    pub(crate) fn can_start(&self) -> bool {
        matches!(self, Self::Idle)
    }

    pub(crate) fn local_result_pending(&self) -> bool {
        matches!(
            self,
            Self::Installing
                | Self::RestartingLocal
                | Self::ReconnectingLocal
                | Self::SettledBeforeReconnect(_)
                | Self::AwaitingLocalResult
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{UpdateProgress as State, UpdateProgressEvent as Event};

    fn outcome() -> Event {
        Event::Outcome(Ok("test".to_string()))
    }

    #[test]
    fn update_progress_handles_both_completion_orders_and_rejects_illegal_events() {
        let installing = State::Idle.transition(Event::Start).expect("start").next;
        assert_eq!(installing, State::Installing);
        assert!(installing.clone().transition(Event::Start).is_err());

        let before_reconnect = installing
            .transition(Event::DaemonClosing)
            .expect("closing")
            .next
            .transition(Event::Reconnecting)
            .expect("reconnecting")
            .next;
        let held = before_reconnect
            .clone()
            .transition(outcome())
            .expect("outcome before reattach");
        assert_eq!(
            held.next.message(),
            Some("Updating Prime Agent — reconnecting…")
        );
        assert!(held.next.local_result_pending());
        assert_eq!(held.settled, None);
        assert_eq!(
            held.next
                .clone()
                .transition(Event::Reconnecting)
                .expect("retry is idempotent")
                .next,
            held.next
        );
        let settled = held
            .next
            .transition(Event::Reattached)
            .expect("reattach releases outcome");
        assert_eq!(settled.next, State::Idle);
        assert_eq!(settled.settled, Some(Ok("test".to_string())));

        let after_reconnect = before_reconnect
            .transition(Event::Reattached)
            .expect("reattach before outcome");
        assert_eq!(after_reconnect.next, State::AwaitingLocalResult);
        assert!(after_reconnect.next.local_result_pending());
        let finished = after_reconnect
            .next
            .transition(outcome())
            .expect("late outcome");
        assert_eq!(finished.next, State::Idle);
        assert_eq!(finished.settled, Some(Ok("test".to_string())));

        let external = State::Idle
            .transition(Event::DaemonClosing)
            .expect("external close")
            .next
            .transition(Event::Reconnecting)
            .expect("external reconnect")
            .next;
        assert_eq!(
            external.clone().transition(Event::Reattached).unwrap().next,
            State::Idle
        );
        assert!(external.transition(outcome()).is_err());
        assert!(State::Idle.transition(Event::Reconnecting).is_err());
        assert!(State::Idle.transition(outcome()).is_err());
        assert!(State::AwaitingLocalResult
            .transition(Event::Reconnecting)
            .is_err());
        assert!(State::AwaitingLocalResult
            .transition(Event::Reattached)
            .is_err());
        assert!(State::AwaitingLocalResult
            .transition(Event::RecoveryExpired)
            .is_err());
    }
}
