use crate::commands::LoopCondition;
use std::time::Duration;

/// Result type alias for command execution using [`Error`].
pub type Result<T = LoopCondition, E = Error> = core::result::Result<T, E>;

/// Errors that can occur while executing a REPL command.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Error when a command is disabled in the current execution mode.
    #[error("Command '{command_name}' is disabled in this mode")]
    CommandDisabled {
        /// The name of the disabled command.
        command_name: String,
    },
    /// Driver error.
    #[error(transparent)]
    DriverError(#[from] rsql_driver::Error),
    /// Formatter error.
    #[error(transparent)]
    FormatterError(#[from] rsql_formatters::Error),
    /// Error when an invalid option is provided for a command.
    #[error("Invalid {command_name} option: {option}")]
    InvalidOption {
        /// The name of the command that received the invalid option.
        command_name: String,
        /// The unrecognized option value.
        option: String,
    },
    /// IO error.
    #[error("{0}")]
    IoError(String),
    /// Error when a command is missing required arguments.
    #[error("{command_name} is missing a required argument: {arguments}")]
    MissingArguments {
        /// The name of the command missing required arguments.
        command_name: String,
        /// The expected argument syntax.
        arguments: String,
    },
    /// A command query exceeded the configured timeout.
    #[error("{label} query timed out after {timeout:?}")]
    QueryTimeout {
        /// Human-readable command label (e.g. `Profile` or `Sample`).
        label: String,
        /// The timeout duration that was exceeded.
        timeout: Duration,
    },
}

/// Converts a [`clearscreen::Error`] into an [`IoError`](Error::IoError).
impl From<clearscreen::Error> for Error {
    fn from(error: clearscreen::Error) -> Self {
        Self::IoError(error.to_string())
    }
}

/// Converts a [`serde_json::Error`] into an [`IoError`](Error::IoError).
impl From<serde_json::Error> for Error {
    fn from(error: serde_json::Error) -> Self {
        Self::IoError(error.to_string())
    }
}

/// Converts a [`std::num::ParseIntError`] into an [`IoError`](Error::IoError).
impl From<std::num::ParseIntError> for Error {
    fn from(error: std::num::ParseIntError) -> Self {
        Self::IoError(error.to_string())
    }
}

/// Converts a [`std::io::Error`] into an [`IoError`](Error::IoError).
impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Self::IoError(error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;
    use test_log::test;

    #[test]
    fn test_clear_screen_error() {
        let std_io_error = std::io::Error::other("test");
        let error = clearscreen::Error::Io(std_io_error);
        let io_error = Error::from(error);

        assert!(io_error.to_string().contains("test"));
    }

    #[test]
    fn test_parse_int_error() {
        let error = u64::from_str("foo").expect_err("expected ParseIntError");
        let io_error = Error::from(error);

        assert_eq!(io_error.to_string(), "invalid digit found in string");
    }

    #[test]
    fn test_serde_json_error() {
        let error = serde_json::from_str::<String>(">").expect_err("expected serde_json error");
        let io_error = Error::from(error);

        assert_eq!(io_error.to_string(), "expected value at line 1 column 1");
    }

    #[test]
    fn test_std_io_error() {
        let error = std::io::Error::other("test");
        let io_error = Error::from(error);

        assert_eq!(io_error.to_string(), "test");
    }
}
