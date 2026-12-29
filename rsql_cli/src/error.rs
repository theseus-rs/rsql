/// Result type alias using [`Error`].
pub type Result<T, E = Error> = core::result::Result<T, E>;

/// Errors that can occur while running the `rsql` CLI.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// CLI argument parsing error.
    #[error(transparent)]
    Clap(#[from] clap::Error),
    /// Core configuration, profile, or keystore error.
    #[error(transparent)]
    Core(#[from] rsql_core::Error),
    /// IO error.
    #[error("{0}")]
    Io(String),
    /// General CLI error message.
    #[error("{0}")]
    Message(String),
    /// Interactive shell error.
    #[error(transparent)]
    Shell(#[from] rsql_repl::shell::Error),
}

/// Converts an [`axoupdater::AxoupdateError`] into an [`Io`](Error::Io) error.
impl From<axoupdater::AxoupdateError> for Error {
    fn from(error: axoupdater::AxoupdateError) -> Self {
        Self::Io(error.to_string())
    }
}

/// Converts a [`chrono::ParseError`] into an [`Io`](Error::Io) error.
impl From<chrono::ParseError> for Error {
    fn from(error: chrono::ParseError) -> Self {
        Self::Io(error.to_string())
    }
}

/// Converts an [`inquire::InquireError`] into an [`Io`](Error::Io) error.
impl From<inquire::InquireError> for Error {
    fn from(error: inquire::InquireError) -> Self {
        Self::Io(error.to_string())
    }
}

/// Converts a [`serde_json::Error`] into an [`Io`](Error::Io) error.
impl From<serde_json::Error> for Error {
    fn from(error: serde_json::Error) -> Self {
        Self::Io(error.to_string())
    }
}

/// Converts a [`std::io::Error`] into an [`Io`](Error::Io) error.
impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error.to_string())
    }
}

/// Converts a [`std::string::FromUtf8Error`] into an [`Io`](Error::Io) error.
impl From<std::string::FromUtf8Error> for Error {
    fn from(error: std::string::FromUtf8Error) -> Self {
        Self::Io(error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_from_chrono_parse_error() {
        let error = chrono::DateTime::parse_from_rfc3339("not-a-timestamp")
            .expect_err("expected parse error");
        let cli_error = Error::from(error);
        assert!(matches!(cli_error, Error::Io(_)));
        assert_ne!(cli_error.to_string(), "");
    }

    #[test]
    fn test_from_inquire_error() {
        let cli_error = Error::from(inquire::InquireError::OperationCanceled);
        assert!(matches!(cli_error, Error::Io(_)));
        assert_ne!(cli_error.to_string(), "");
    }

    #[test]
    fn test_from_serde_json_error() {
        let error = serde_json::from_str::<String>(">").expect_err("expected JSON error");
        let cli_error = Error::from(error);
        assert_eq!(cli_error.to_string(), "expected value at line 1 column 1");
    }

    #[test]
    fn test_from_std_io_error() {
        let error = std::io::Error::other("io failure");
        let cli_error = Error::from(error);
        assert_eq!(cli_error.to_string(), "io failure");
    }

    #[test]
    fn test_from_utf8_error() {
        let error = String::from_utf8(vec![0, 159, 146, 150]).expect_err("expected UTF-8 error");
        let cli_error = Error::from(error);
        assert_eq!(
            cli_error.to_string(),
            "invalid utf-8 sequence of 1 bytes from index 1"
        );
    }

    #[test]
    fn test_message_display() {
        let cli_error = Error::Message("something failed".to_string());
        assert_eq!(cli_error.to_string(), "something failed");
    }

    #[test]
    fn test_from_wrapped_errors() {
        let clap_error = Error::from(clap::Error::raw(
            clap::error::ErrorKind::InvalidValue,
            "bad arg",
        ));
        assert!(matches!(clap_error, Error::Clap(_)));
        assert!(clap_error.to_string().contains("bad arg"));

        let core_error = Error::from(rsql_core::Error::Configuration("bad config".to_string()));
        assert!(matches!(core_error, Error::Core(_)));
        assert_eq!(core_error.to_string(), "bad config");

        let shell_error = Error::from(rsql_repl::shell::Error::IoError("shell io".to_string()));
        assert!(matches!(shell_error, Error::Shell(_)));
        assert_eq!(shell_error.to_string(), "shell io");
    }
}
