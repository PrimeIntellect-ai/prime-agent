pub mod abort;
pub mod agent;
pub mod agent_loop;
pub mod scripted;
pub mod stream;
pub mod types;
pub mod validation;

use std::future::Future;
use std::pin::Pin;
use std::time::{SystemTime, UNIX_EPOCH};

pub type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Unix timestamp in milliseconds, mirroring `Date.now()` in the TS reference.
///
/// # Panics
///
/// Panics if the epoch timestamp exceeds i64 milliseconds — beyond year 292 million.
#[must_use]
pub fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| {
        i64::try_from(d.as_millis()).expect("millis since epoch fit in i64")
    })
}
