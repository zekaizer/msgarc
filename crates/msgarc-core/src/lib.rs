//! msgarc core: storage, text processing, plugin execution and the pipeline stages.

pub mod clock;
mod error;
pub mod platform;
pub mod store;
pub mod text;

pub use error::{Error, Result};
