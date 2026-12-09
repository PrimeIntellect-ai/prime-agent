//! Settings subsystem: typed settings documents, global/project storage,
//! legacy migrations, and the manager.

pub(crate) mod interactive_settings;
pub(crate) mod load;
pub(crate) mod manager;
pub(crate) mod merge;
pub(crate) mod storage;
pub(crate) mod types;

#[cfg(test)]
mod persistence_tests;

pub use manager::{IdleEviction, SettingsError, SettingsManager, DEFAULT_IDLE_EVICTION_MINUTES};
pub use storage::{
    FileSettingsStorage, InMemorySettingsStorage, SettingsScope, SettingsStorage, CONFIG_DIR_NAME,
};
pub use types::{
    AgentInboxMode, AutoRefineSettings, AutonomousSettings, BotGitIdentity, BotSecretDef,
    CompactionSettings, QueueModeSetting, Settings, ThinkingLevelSetting, TransportSetting,
    UpdateChannel, WebSearchProvider, DEFAULT_BOTS_MAX_CPU, DEFAULT_BOTS_MAX_MEMORY_GB,
};
