//! Client connections: accept, authenticate, and the frame/event plumbing
//! between the worker and its supervisor.

mod attach;
mod auth;
mod frame;
mod serve;
mod write;

pub(crate) use auth::AuthOutcome;
pub(crate) use frame::{ConnectionSink, EventPump, OutboundFrame};
