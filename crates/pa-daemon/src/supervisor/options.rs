use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct SupervisorOptions {
    pub socket_path: PathBuf,
    pub agent_dir: PathBuf,
}

#[derive(Debug, Clone)]
pub(crate) enum ClientRouting {
    Broadcast,
    BroadcastExcept { connection_id: String },
    RosterSubscribers,
}
