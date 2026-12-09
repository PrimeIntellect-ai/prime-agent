use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UpdateState {
    Acquire,
    Join,
    Planning,
    Downloading,
    Staged,
    Preparing,
    Prepared,
    Stopping,
    Stopped,
    Activating,
    Booting,
    Restoring,
    Rollback,
    Complete,
    Skipped,
    Aborted,
    Failed,
}

impl UpdateState {
    #[must_use]
    pub fn successors(self) -> &'static [UpdateState] {
        match self {
            Self::Acquire => &[UpdateState::Join, UpdateState::Planning],
            Self::Join | Self::Complete | Self::Skipped | Self::Aborted | Self::Failed => &[],
            Self::Planning => &[
                UpdateState::Downloading,
                UpdateState::Skipped,
                UpdateState::Rollback,
            ],
            Self::Downloading => &[UpdateState::Staged, UpdateState::Aborted],
            Self::Staged => &[UpdateState::Preparing, UpdateState::Aborted],
            Self::Preparing => &[UpdateState::Prepared, UpdateState::Aborted],
            Self::Prepared => &[UpdateState::Stopping, UpdateState::Aborted],
            Self::Stopping => &[UpdateState::Stopped, UpdateState::Aborted],
            Self::Stopped => &[UpdateState::Activating, UpdateState::Rollback],
            Self::Activating => &[UpdateState::Booting, UpdateState::Rollback],
            Self::Booting => &[UpdateState::Restoring, UpdateState::Rollback],
            Self::Restoring => &[UpdateState::Complete],
            Self::Rollback => &[UpdateState::Booting, UpdateState::Failed],
        }
    }

    #[must_use]
    pub fn is_terminal(self) -> bool {
        self.successors().is_empty()
    }
}

#[must_use]
pub fn update_transition_allowed(from: UpdateState, to: UpdateState) -> bool {
    from.successors().contains(&to)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPEC_EDGES: &[(UpdateState, UpdateState)] = &[
        (UpdateState::Acquire, UpdateState::Join),
        (UpdateState::Acquire, UpdateState::Planning),
        (UpdateState::Planning, UpdateState::Downloading),
        (UpdateState::Planning, UpdateState::Skipped),
        (UpdateState::Planning, UpdateState::Rollback),
        (UpdateState::Downloading, UpdateState::Staged),
        (UpdateState::Downloading, UpdateState::Aborted),
        (UpdateState::Staged, UpdateState::Preparing),
        (UpdateState::Staged, UpdateState::Aborted),
        (UpdateState::Preparing, UpdateState::Prepared),
        (UpdateState::Preparing, UpdateState::Aborted),
        (UpdateState::Prepared, UpdateState::Stopping),
        (UpdateState::Prepared, UpdateState::Aborted),
        (UpdateState::Stopping, UpdateState::Stopped),
        (UpdateState::Stopping, UpdateState::Aborted),
        (UpdateState::Stopped, UpdateState::Activating),
        (UpdateState::Stopped, UpdateState::Rollback),
        (UpdateState::Activating, UpdateState::Booting),
        (UpdateState::Activating, UpdateState::Rollback),
        (UpdateState::Booting, UpdateState::Restoring),
        (UpdateState::Booting, UpdateState::Rollback),
        (UpdateState::Rollback, UpdateState::Booting),
        (UpdateState::Rollback, UpdateState::Failed),
        (UpdateState::Restoring, UpdateState::Complete),
    ];

    const ALL: &[UpdateState] = &[
        UpdateState::Acquire,
        UpdateState::Join,
        UpdateState::Planning,
        UpdateState::Downloading,
        UpdateState::Staged,
        UpdateState::Preparing,
        UpdateState::Prepared,
        UpdateState::Stopping,
        UpdateState::Stopped,
        UpdateState::Activating,
        UpdateState::Booting,
        UpdateState::Restoring,
        UpdateState::Rollback,
        UpdateState::Complete,
        UpdateState::Skipped,
        UpdateState::Aborted,
        UpdateState::Failed,
    ];

    #[test]
    fn transition_table_matches_spec_exactly() {
        for from in ALL {
            for to in ALL {
                let allowed = update_transition_allowed(*from, *to);
                let expected = SPEC_EDGES.contains(&(*from, *to));
                assert_eq!(
                    allowed, expected,
                    "transition {from:?} -> {to:?}: allowed={allowed}, spec={expected}"
                );
            }
        }
    }

    #[test]
    fn every_state_has_an_outgoing_or_terminal_role() {
        for state in ALL {
            if state.is_terminal() {
                assert!(state.successors().is_empty());
            } else {
                assert!(
                    !state.successors().is_empty(),
                    "non-terminal state {state:?} has no legal successor"
                );
            }
        }
    }
}
