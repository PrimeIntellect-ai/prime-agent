pub mod coordinator;
pub mod daemon_restart;
pub mod intent;
mod legacy_admission;
mod legacy_restart;
mod legacy_roster;
pub mod phases;
pub mod plan;
pub mod report;
pub mod status;
pub mod successor;
pub mod swap;
pub mod update_command;

use std::path::PathBuf;

use anyhow::{anyhow, Result};

/// # Errors
/// Returns an error when the executable path cannot be resolved or the binary
/// does not run from a managed install root.
pub fn activation_root() -> Result<PathBuf> {
    pa_core::update::install::install_root_of(&std::env::current_exe()?)
        .ok_or_else(|| anyhow!("the current binary does not run from a managed install root"))
}
