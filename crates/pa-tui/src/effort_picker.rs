use crate::choice_picker::ChoicePicker;

#[must_use]
pub fn level_description(level: &str) -> &'static str {
    match level {
        "off" => "No reasoning",
        "minimal" => "Very brief reasoning",
        "low" => "Light reasoning",
        "medium" => "Moderate reasoning",
        "high" => "Deep reasoning",
        "xhigh" => "Very deep reasoning",
        "max" => "Maximum reasoning",
        _ => "",
    }
}

#[derive(Debug)]
pub(crate) enum EffortCommandOutcome {
    Open(ChoicePicker),
    Unsupported,
    Unknown {
        requested: String,
        levels: Vec<String>,
    },
    Apply {
        level: String,
    },
}

pub(crate) fn effort_command(
    levels: &[String],
    current: Option<&str>,
    arg: &str,
) -> EffortCommandOutcome {
    if levels.is_empty() {
        return EffortCommandOutcome::Unsupported;
    }
    let requested = arg.trim().to_lowercase();
    if requested.is_empty() {
        return EffortCommandOutcome::Open(ChoicePicker::effort(levels, current));
    }
    if !levels.iter().any(|level| level == &requested) {
        return EffortCommandOutcome::Unknown {
            requested,
            levels: levels.to_vec(),
        };
    }
    EffortCommandOutcome::Apply { level: requested }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn levels() -> Vec<String> {
        ["off", "low", "medium", "high"]
            .iter()
            .map(ToString::to_string)
            .collect()
    }

    #[test]
    fn an_empty_level_list_reports_the_unsupported_model() {
        assert!(matches!(
            effort_command(&[], None, ""),
            EffortCommandOutcome::Unsupported
        ));
    }

    #[test]
    fn a_missing_argument_opens_the_picker() {
        let outcome = effort_command(&levels(), Some("medium"), "");
        let EffortCommandOutcome::Open(picker) = outcome else {
            panic!("expected the picker to open, got {outcome:?}")
        };
        assert_eq!(picker.checked("medium"), Some(true));
        assert_eq!(picker.checked("low"), Some(false));
    }

    #[test]
    fn a_known_argument_applies_directly() {
        match effort_command(&levels(), None, " HIGH ") {
            EffortCommandOutcome::Apply { level } => assert_eq!(level, "high"),
            outcome => panic!("expected apply, got {outcome:?}"),
        }
    }

    #[test]
    fn an_unknown_argument_carries_the_ts_error_inputs() {
        let available = levels();
        match effort_command(&available, None, "sideways") {
            EffortCommandOutcome::Unknown { requested, levels } => {
                assert_eq!(requested, "sideways");
                assert_eq!(levels, available);
            }
            outcome => panic!("expected unknown, got {outcome:?}"),
        }
    }
}
