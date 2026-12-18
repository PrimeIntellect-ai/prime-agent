//! The client's mirror of the daemon's agent run, and the one writer that also owns whether the
//! working loader shows.
use std::time::Instant;

use super::{AgentView, SessionUi, WorkingState};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RunState {
    Idle,
    /// A prompt was submitted on an idle session and its run has not started yet.
    /// `since_generation` records the first submission generation of this idle-to-submitted
    /// window so a delayed `Admitted` ack from an earlier window cannot corrupt this one.
    Submitted {
        since_generation: u64,
    },
    /// The daemon accepted a submitted prompt without starting its run (a parked runner answers
    /// at once; a started run's `agent_start` arrives before its ack): a later submit's failure
    /// keeps the state.
    Admitted,
    /// `agent_start` .. `agent_end`.
    Running,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RunEvent {
    Submitted {
        generation: u64,
    },
    /// The daemon accepted a submit; an ack from an older window or after its run started or ended
    /// changes nothing.
    Admitted {
        generation: u64,
    },
    /// A submit failed or its outcome is unknown; a run the daemon did start still arrives as
    /// `Started`. `others_in_flight` keeps the state while another submit can still start it.
    SubmitFailed {
        others_in_flight: bool,
    },
    /// An abort withdraws a not-yet-started prompt without any frame; a started run still ends
    /// with its `agent_end`.
    Interrupted,
    Started,
    Ended,
    Attached {
        streaming: bool,
    },
}

impl RunState {
    fn next(self, event: RunEvent) -> RunState {
        use RunState::{Admitted, Idle, Running, Submitted};
        match (self, event) {
            (
                Idle | Submitted { .. } | Admitted | Running,
                RunEvent::Started | RunEvent::Attached { streaming: true },
            ) => Running,
            (
                Idle | Submitted { .. } | Admitted | Running,
                RunEvent::Ended | RunEvent::Attached { streaming: false },
            )
            | (Submitted { .. } | Admitted, RunEvent::Interrupted)
            | (
                Submitted { .. },
                RunEvent::SubmitFailed {
                    others_in_flight: false,
                },
            ) => Idle,
            (Idle, RunEvent::Submitted { generation }) => Submitted {
                since_generation: generation,
            },
            (Submitted { since_generation }, RunEvent::Admitted { generation })
                if generation >= since_generation =>
            {
                Admitted
            }
            (
                Idle,
                RunEvent::Interrupted | RunEvent::SubmitFailed { .. } | RunEvent::Admitted { .. },
            )
            | (
                Submitted { .. },
                RunEvent::Submitted { .. }
                | RunEvent::Admitted { .. }
                | RunEvent::SubmitFailed {
                    others_in_flight: true,
                },
            )
            | (
                Admitted,
                RunEvent::Submitted { .. }
                | RunEvent::SubmitFailed { .. }
                | RunEvent::Admitted { .. },
            )
            | (
                Running,
                RunEvent::Submitted { .. }
                | RunEvent::Interrupted
                | RunEvent::SubmitFailed { .. }
                | RunEvent::Admitted { .. },
            ) => self,
        }
    }
}

impl SessionUi {
    pub(crate) fn run_busy(&self) -> bool {
        match self.run_state {
            RunState::Idle => false,
            RunState::Submitted { .. } | RunState::Admitted | RunState::Running => true,
        }
    }

    /// Whether the run has actually STARTED (`agent_start` seen). A submitted or
    /// admitted prompt has no run yet, so a tool frame in that window belongs to
    /// the previous run and must land on nothing: admitting it would mount a
    /// card whose timer keeps ticking on later paints.
    pub(crate) fn run_started(&self) -> bool {
        matches!(self.run_state, RunState::Running)
    }

    /// Every run or turn start restarts the loader; a re-attached run anchors it at the LAST
    /// HUMAN PROMPT (the operator's 2026-09-28 rule).
    pub(crate) fn apply_run_event(&mut self, event: RunEvent, view: &mut AgentView) {
        let was = self.run_state;
        self.run_state = was.next(event);
        match self.run_state {
            RunState::Idle => {
                view.working = None;
                view.working_since = None;
                // A completed bash card held while the run was busy must not strand when the
                // submission fails (or an abort lands) before any run starts.
                Self::flush_pending_bash(view);
                return;
            }
            RunState::Submitted { .. } | RunState::Admitted | RunState::Running => {}
        }
        let since = match event {
            RunEvent::Started => Instant::now(),
            RunEvent::Attached { .. } => self
                .loader_anchor_ms
                .and_then(Self::loader_anchor_instant)
                .unwrap_or_else(Instant::now),
            RunEvent::Submitted { .. } => match was {
                RunState::Idle => Instant::now(),
                RunState::Submitted { .. } | RunState::Admitted | RunState::Running => return,
            },
            RunEvent::Admitted { .. }
            | RunEvent::SubmitFailed { .. }
            | RunEvent::Interrupted
            | RunEvent::Ended => return,
        };
        view.working = Some(WorkingState {
            activity: "Waiting",
            message: None,
            download: false,
            tokens: 0,
            elapsed_secs: 0,
        });
        view.working_since = Some(since);
        self.working_tokens.reset();
    }
}

#[cfg(test)]
mod tests {
    use super::{RunEvent, RunState};

    const FAILED: RunEvent = RunEvent::SubmitFailed {
        others_in_flight: false,
    };

    fn submitted(generation: u64) -> RunEvent {
        RunEvent::Submitted { generation }
    }

    fn admitted(generation: u64) -> RunEvent {
        RunEvent::Admitted { generation }
    }

    fn after(events: &[RunEvent]) -> RunState {
        events
            .iter()
            .fold(RunState::Idle, |state, event| state.next(*event))
    }

    #[test]
    fn an_admitted_prompt_survives_another_submits_failure() {
        // The invariant the state machine keeps on purpose: an admitted prompt's
        // run has not started yet, so a DIFFERENT submit's failure must not clear
        // it (the daemon will still start it, and `Started` follows).
        assert_eq!(
            after(&[
                submitted(1),
                admitted(1),
                RunEvent::SubmitFailed {
                    others_in_flight: false,
                },
            ]),
            RunState::Admitted,
            "admission outranks another submit's failure"
        );
    }

    #[test]
    fn stale_admission_from_prior_submission_does_not_wedge_newer_submit() {
        assert_eq!(
            after(&[
                submitted(1),
                RunEvent::Started,
                RunEvent::Ended,
                submitted(2),
                admitted(1),
                FAILED,
            ]),
            RunState::Idle,
            "delayed ack from a finished run must not move a newer submit into Admitted"
        );
        assert_eq!(
            after(&[
                submitted(1),
                RunEvent::Interrupted,
                submitted(2),
                admitted(1),
                FAILED,
            ]),
            RunState::Idle,
            "delayed ack from an interrupted submit must not wedge a newer failed submit"
        );
        assert_eq!(
            after(&[
                RunEvent::Started,
                submitted(1),
                RunEvent::Ended,
                submitted(2),
                admitted(1),
                FAILED,
            ]),
            RunState::Idle,
            "delayed ack from a prompt queued during a prior run must not wedge a newer failed submit"
        );
    }

    #[test]
    fn active_window_admission_survives_sibling_submit_failure() {
        assert_eq!(
            after(&[submitted(1), submitted(2), admitted(1), FAILED]),
            RunState::Admitted,
            "genuine admission for an active-window submit keeps Admitted when a sibling submit fails"
        );
        assert_eq!(
            after(&[
                submitted(1),
                submitted(2),
                RunEvent::SubmitFailed {
                    others_in_flight: true,
                },
                admitted(2),
            ]),
            RunState::Admitted,
            "second submit in the same window can still transition Submitted to Admitted"
        );
    }

    #[test]
    fn a_failed_or_lost_submit_never_strands_the_loader() {
        assert_eq!(
            after(&[submitted(1), FAILED]),
            RunState::Idle,
            "a refused, unreachable or unanswered submit returns to idle"
        );
        assert_eq!(
            after(&[submitted(1), FAILED, RunEvent::Started]),
            RunState::Running,
            "a run the daemon started anyway still shows"
        );
        assert_eq!(
            after(&[RunEvent::Started, submitted(1), FAILED]),
            RunState::Running,
            "a queued prompt's failure never ends the live run"
        );
        let other_pending = RunEvent::SubmitFailed {
            others_in_flight: true,
        };
        assert_eq!(
            after(&[submitted(1), submitted(2), other_pending]),
            RunState::Submitted {
                since_generation: 1,
            },
            "a failed submit keeps the state while another submit is still in flight"
        );
        assert_eq!(
            after(&[submitted(1), admitted(1), submitted(2), FAILED]),
            RunState::Admitted,
            "a later submit's failure keeps an admitted prompt whose run has not started"
        );
        assert_eq!(
            after(&[RunEvent::Started, RunEvent::Ended, admitted(1)]),
            RunState::Idle,
            "an ack that arrives after its run ended changes nothing"
        );
        assert_eq!(
            after(&[submitted(1), RunEvent::Interrupted]),
            RunState::Idle,
            "an abort before the run starts clears the loader"
        );
        assert_eq!(
            after(&[submitted(1), RunEvent::Interrupted, RunEvent::Started]),
            RunState::Running,
            "a prompt the daemon had already picked up still shows its run"
        );
        assert_eq!(
            after(&[submitted(1), admitted(1), RunEvent::Interrupted]),
            RunState::Idle,
            "an abort withdraws an admitted prompt before its run starts"
        );
        assert_eq!(
            after(&[RunEvent::Started, RunEvent::Interrupted]),
            RunState::Running,
            "a started run waits for its agent_end"
        );
    }
}
