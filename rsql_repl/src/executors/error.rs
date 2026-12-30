use std::time::Duration;

/// Result type alias for executor operations using [`Error`].
pub type Result<T, E = Error> = core::result::Result<T, E>;

/// Errors that can occur while parsing or executing SQL statements and REPL commands.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Command error.
    #[error(transparent)]
    CommandError(#[from] crate::commands::Error),
    /// Dot-commands are disabled in SQL-only mode.
    #[error("Command '{command}' is disabled in SQL-only mode")]
    CommandDisabled {
        /// The rejected command text.
        command: String,
    },
    /// Driver error.
    #[error(transparent)]
    DriverError(#[from] rsql_driver::Error),
    /// Format error.
    #[error(transparent)]
    FormatError(#[from] rsql_formatters::Error),
    /// Error when an invalid command is given.
    #[error("Invalid command {command_name}")]
    InvalidCommand {
        /// The unrecognized command name.
        command_name: String,
    },
    /// IO error.
    #[error("{0}")]
    IoError(String),
    /// A SQL statement exceeded the configured timeout.
    #[error("Query timed out after {timeout:?}")]
    QueryTimeout {
        /// The timeout duration that was exceeded.
        timeout: Duration,
    },
    /// A SQL statement is not permitted in read-only mode.
    #[error("Statement is not permitted in read-only mode")]
    ReadOnlyViolation,
}

/// Converts a [`indicatif::style::TemplateError`] into an [`IoError`](Error::IoError).
impl From<indicatif::style::TemplateError> for Error {
    fn from(error: indicatif::style::TemplateError) -> Self {
        Self::IoError(error.to_string())
    }
}

/// Converts a [`regex::Error`] into an [`IoError`](Error::IoError).
impl From<regex::Error> for Error {
    fn from(error: regex::Error) -> Self {
        Self::IoError(error.to_string())
    }
}

/// Converts a [`std::io::Error`] into an [`IoError`](Error::IoError).
impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Self::IoError(error.to_string())
    }
}

/// Converts a [`sqlparser::parser::ParserError`] into an [`IoError`](Error::IoError).
impl From<sqlparser::parser::ParserError> for Error {
    fn from(error: sqlparser::parser::ParserError) -> Self {
        Self::IoError(error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn test_template_error() {
        let result = indicatif::ProgressStyle::with_template("{:^3");
        let error = result.err().expect("Error");
        let template_error = Error::from(error);
        assert!(template_error.to_string().contains(':'));
    }

    #[test]
    fn test_regex_error() {
        let error = regex::Error::Syntax("test".to_string());
        let io_error = Error::from(error);

        assert_eq!(io_error.to_string(), "test");
    }

    #[test]
    fn test_std_io_error() {
        let error = std::io::Error::other("test");
        let io_error = Error::from(error);

        assert_eq!(io_error.to_string(), "test");
    }

    #[test]
    fn test_parser_error() {
        let error = sqlparser::parser::ParserError::ParserError("test".to_string());
        let io_error = Error::from(error);

        assert_eq!(io_error.to_string(), "sql parser error: test");
    }
}
