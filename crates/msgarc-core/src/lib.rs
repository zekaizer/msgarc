//! msgarc core: storage, text processing, plugin execution and the pipeline stages.

pub mod attachment;
pub mod clock;
pub mod cold;
pub mod config;
pub mod control;
pub mod daemon;
pub mod embed;
mod error;
pub mod mcp;
pub mod pipeline;
pub mod platform;
pub mod plugin;
pub mod prune;
pub mod query;
pub mod scheduler;
pub mod search;
pub mod store;
pub mod text;

pub use error::{Error, Result};
