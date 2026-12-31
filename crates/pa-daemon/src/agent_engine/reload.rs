//! The session's live-input reload (`/reload`'s daemon half): re-read the
//! MCP manager's settings and auth state — the pieces another process (a
//! `/mcp` key flow) can change under a running session. Request auth
//! needs no rebind: the live session's stream re-resolves it from the
//! credential store on every provider call (the TS streamFn), so a
//! rotated credential serves the next request with or without a reload.
use super::AgentSessionEngine;

impl AgentSessionEngine {
    /// `/reload`'s session half: re-read the MCP manager's live inputs.
    /// A failed auth-store read fails the reload (the manager keeps its
    /// previous credentials) instead of answering a success the session
    /// did not apply.
    pub(crate) fn reload_live_inputs(&self) -> Result<(), String> {
        let _reload_serialized = self.reload_lock.blocking_lock();
        {
            let mut manager = self
                .mcp
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let auth_reload = manager.reload_auth_storage();
            manager.refresh();
            auth_reload?;
        }
        let core = self.session.blocking_lock().clone();
        if let Some(core) = core {
            let reloaded = core
                .discover_reloaded_skills_and_prompts()
                .map_err(|error| format!("skill/prompt reload failed: {error:#}"))?;
            self.runtime
                .block_on(core.apply_reloaded_skills_and_prompts(reloaded));
        }
        Ok(())
    }
}
