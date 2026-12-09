use pa_core::update::version::UpdateChannel;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SelfUpdateOptions {
    pub force: bool,
    pub rollback: bool,
    pub channel: Option<UpdateChannel>,
    pub archive: Option<std::path::PathBuf>,
    pub source: Option<String>,
}

pub fn settings_channel_wire_name(channel: pa_core::settings::UpdateChannel) -> &'static str {
    UpdateChannel::wire_name(match channel {
        pa_core::settings::UpdateChannel::Stable => UpdateChannel::Stable,
        pa_core::settings::UpdateChannel::Nightly => UpdateChannel::Nightly,
    })
}

pub fn confirm_nightly_switch(
    force: bool,
    channel: Option<UpdateChannel>,
    persisted_wire: Option<&str>,
    stdin_is_terminal: bool,
) -> Option<i32> {
    if channel != Some(UpdateChannel::Nightly) || persisted_wire == Some("nightly") {
        return None;
    }
    println!(
        "Nightly releases are unreleased Prime Agent builds. They can be broken, and a broken update can leave Prime Agent unusable until you roll back or reinstall."
    );
    let abort_code = if std::env::var(crate::public_command::SELF_UPDATE_INTERACTIVE_CHILD_ENV)
        .as_deref()
        == Ok("1")
    {
        75
    } else {
        1
    };
    if !force {
        if !stdin_is_terminal {
            eprintln!(
                "Switching to the nightly channel needs confirmation. Re-run with --force to proceed."
            );
            return Some(abort_code);
        }
        if !crate::daemon_discovery::stop::prompt_yes_no(
            "Switching to the nightly channel and continue with the update?",
        ) {
            println!("Update cancelled. Nothing was changed.");
            return Some(abort_code);
        }
    }
    None
}

pub fn run(options: &SelfUpdateOptions, persisted_wire: Option<&str>) -> i32 {
    let channel = options
        .channel
        .or_else(|| persisted_wire.and_then(UpdateChannel::from_wire));
    let command_options = crate::update_flow::update_command::UpdateCommandOptions {
        force: options.force,
        rollback: options.rollback,
        channel,
        archive: options.archive.clone(),
        source: options.source.clone(),
    };
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("Error: Could not start the update runtime: {error}.");
            return 1;
        }
    };
    match runtime.block_on(crate::update_flow::update_command::run_update_command(
        &command_options,
    )) {
        Ok(code) => {
            let flag_wire = options.channel.map(UpdateChannel::wire_name);
            if (code == 0 || code == 75) && flag_wire.is_some() && flag_wire != persisted_wire {
                let wire = flag_wire.unwrap_or_default();
                if let Ok(cwd) = std::env::current_dir() {
                    let settings_channel = match wire {
                        "nightly" => pa_core::settings::UpdateChannel::Nightly,
                        _ => pa_core::settings::UpdateChannel::Stable,
                    };
                    let mut settings = pa_core::settings::SettingsManager::create(
                        &cwd,
                        crate::config::get_agent_dir(),
                    );
                    if settings.set_update_channel(settings_channel).is_ok() {
                        println!("Updates now follow the {wire} channel.");
                    }
                }
            }
            code
        }
        Err(error) => {
            eprintln!("Error: {error:#}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NON_TTY: bool = false;

    #[test]
    fn a_nightly_switch_needs_confirmation_on_a_non_tty_run() {
        let abort =
            confirm_nightly_switch(false, Some(UpdateChannel::Nightly), Some("stable"), NON_TTY);
        assert_eq!(abort, Some(1), "an unconfirmed switch aborts with failure");
        assert_eq!(
            confirm_nightly_switch(
                false,
                Some(UpdateChannel::Nightly),
                Some("nightly"),
                NON_TTY
            ),
            None
        );
        assert_eq!(
            confirm_nightly_switch(false, Some(UpdateChannel::Stable), Some("stable"), NON_TTY),
            None
        );
        assert_eq!(confirm_nightly_switch(false, None, None, NON_TTY), None);
    }

    #[test]
    fn force_confirms_the_switch_without_a_tty() {
        assert_eq!(
            confirm_nightly_switch(true, Some(UpdateChannel::Nightly), Some("stable"), NON_TTY),
            None,
            "--force is how a scripted switch skips the confirmation"
        );
    }

    #[test]
    fn the_settings_wire_name_matches_the_update_vocabulary() {
        assert_eq!(
            settings_channel_wire_name(pa_core::settings::UpdateChannel::Stable),
            "stable"
        );
        assert_eq!(
            settings_channel_wire_name(pa_core::settings::UpdateChannel::Nightly),
            "nightly"
        );
    }
}
