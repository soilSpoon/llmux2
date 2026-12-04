//! Shared contracts for routing, configuration, and upstream adapters.

mod acp;
mod adapter;
mod autoclaw;
mod devin;
mod error;
pub mod leg_state;
mod model;
mod nous;
mod persist;
pub mod provider;
mod request;
mod spool;
mod upstream;
pub mod upstream_expiry;

pub use acp::*;
pub use adapter::*;
pub use autoclaw::*;
pub use devin::*;
pub use error::*;
pub use leg_state::*;
pub use model::*;
pub use nous::*;
pub use persist::*;
pub use request::*;
pub use spool::*;
pub use upstream::*;
