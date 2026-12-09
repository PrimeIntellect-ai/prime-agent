pub mod bundled;
pub mod cache;
pub mod compat;
pub mod fetch;
pub mod offline;
pub mod pinning;
pub mod prime_inference;
pub mod schema;
pub mod transports;

mod chain;

pub use chain::{CatalogRefreshReport, ModelCatalog, PrimeCredentials, RefreshTrigger};
pub use pa_types::ai::Model;

pub const CATALOG_REFRESH_INTERVAL_MS: u64 = 60 * 60_000;
