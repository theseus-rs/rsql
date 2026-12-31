mod command;
mod error;
mod executor;
mod sql;

pub use error::{Error, Result};
pub use executor::Executor;
pub(crate) use executor::{configure_read_only_session, split_commands};
