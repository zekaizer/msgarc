//! The Jira Data Center source plugin (R51, ADR 0017). `docs/design/plugins.md`, "Jira plugin",
//! describes its configuration, its items and how it reads incrementally.
// The binary that uses every part arrives with the HTTP client.
#![cfg_attr(not(test), allow(dead_code))]

mod config;
mod fetch;
mod item;
mod jira;
mod wiki;

pub use config::Config;
