//! The factory host bridge: the session seam that exposes the kernel's
//! factory surface (`factory.graph/status/watch/run/stop/resume`) to the
//! daemon and TUI, the `/factory` view's lane.
//!
//! The factory itself lives in the kernel (`rlm/factory.py`, the Rust port's
//! Python kernel architecture — the executor owns the run registry in kernel
//! memory), so this bridge is host->kernel: the session engine validates the
//! request, prefights a `run` before any child spawns, and rides the
//! out-of-band `factory_activity` kernel frame (the `bash_activity`
//! precedent — a running cell never delays the live view).
//!
//! The module follows the `system_router_host` pattern from #3184: a config
//! struct of session facts captured in `create_session` (the daemon model
//! allowlist pin, the session model), a registry-backed model preflight
//! (exact catalog match, TS short form, the stale-provider gate) that fails
//! loudly before a run starts, and a unit battery in the child module. The
//! direction differs by design: #3184 registers a kernel->host handler, while
//! the factory bridge serves daemon/TUI->kernel requests through
//! [`SessionEngine::factory_activity`]; the executor's own children ride the
//! existing `rlm.spawn` host path, where the daemon allowlist pin is
//! enforced per spawn.

use std::path::PathBuf;

mod dispatch;
mod run;
mod wire;

/// The session facts the factory bridge resolves against, captured in
/// `create_session` (the #3184 `SystemRouterHostConfig` capture shape).
#[derive(Clone)]
pub struct FactoryHostConfig {
    /// The agent directory: the model registry and auth cache resolve
    /// against it (the `run` preflight's model resolution).
    pub agent_dir: PathBuf,
    /// The global harness state directory (factory spec lookup).
    pub global_harness_dir: PathBuf,
    /// The session's local harness state directory, when it has one
    /// (depth-0 daemon sessions; `None` for engines without artifacts).
    pub local_harness_dir: Option<PathBuf>,
    /// The session model (the agent-side descriptor `create_session`
    /// requires): the declared-selector preflight's stale-provider gate and
    /// the equality fallback for a selector the catalog does not carry (the
    /// spawn path owns the full resolution). The descriptor is lossy by
    /// design, so the preflight crosses it back to the ai side field by
    /// field for the auth check (the #3184 field mapping).
    pub session_model: Option<pa_agent::types::Model>,
    /// The daemon `allowedModels` pin, enforced on every resolved model the
    /// preflight accepts (the per-spawn enforcement stays on the
    /// `rlm.spawn` host path).
    pub allowed_models: Option<Vec<String>>,
}

/// The factory host bridge built from [`FactoryHostConfig`]; held by the
/// session engine, reached through [`SessionEngine::factory_activity`].
#[derive(Clone)]
pub struct FactoryHost {
    config: FactoryHostConfig,
}

impl FactoryHost {
    #[must_use]
    pub fn new(config: FactoryHostConfig) -> Self {
        Self { config }
    }
}

pub use dispatch::{
    machine_library, machine_library_levels, register_factory_check_host_handler,
    register_factory_compile_host_handler, register_factory_emit_host_handlers,
};
pub use wire::{
    FactoryActivityRequest, FACTORY_CHECK_REQUEST_TYPE, FACTORY_COMPILE_REQUEST_TYPE,
    FACTORY_DESCRIBE_REQUEST_TYPE, FACTORY_FILES_DIR, FACTORY_OUTPUTS_FILE,
    FACTORY_VALIDATE_REQUEST_TYPE,
};

#[cfg(test)]
use dispatch::{compile_machine, emit_outputs};

// The unit battery lives in the child module (factory_host::tests).
#[cfg(test)]
mod tests;
