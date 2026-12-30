/// Result type alias using [`Error`].
pub type Result<T, E = Error> = core::result::Result<T, E>;

/// Errors that can occur while loading configuration, managing profiles, or accessing the
/// keystore.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Configuration error.
    #[error("{0}")]
    Configuration(String),
    /// Invalid duration string.
    #[error("{0}")]
    InvalidDuration(String),
    /// Invalid profile name.
    #[error("{0}")]
    InvalidProfileName(String),
    /// IO error.
    #[error("{0}")]
    IoError(String),
    /// OS keystore error.
    #[error("{0}")]
    Keystore(String),
    /// Profile secret is required but missing from the keystore.
    #[error("{0}")]
    MissingSecret(String),
    /// Requested profile was not found.
    #[error("{0}")]
    ProfileNotFound(String),
}

/// Converts a [`config::ConfigError`] into a [`Configuration`](Error::Configuration) error.
impl From<config::ConfigError> for Error {
    fn from(error: config::ConfigError) -> Self {
        Self::Configuration(error.to_string())
    }
}

/// Converts a [`std::io::Error`] into an [`IoError`](Error::IoError).
impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Self::IoError(error.to_string())
    }
}

/// Converts a [`tracing::metadata::ParseLevelFilterError`] into a
/// [`Configuration`](Error::Configuration) error.
impl From<tracing::metadata::ParseLevelFilterError> for Error {
    fn from(error: tracing::metadata::ParseLevelFilterError) -> Self {
        Self::Configuration(error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;
    use tracing::level_filters::LevelFilter;

    #[test]
    fn test_from_config_error() {
        let error = config::ConfigError::Message("invalid setting".to_string());
        let core_error = Error::from(error);
        assert!(matches!(core_error, Error::Configuration(_)));
        assert_eq!(core_error.to_string(), "invalid setting");
    }

    #[test]
    fn test_from_io_error() {
        let error = std::io::Error::other("disk full");
        let core_error = Error::from(error);
        assert!(matches!(core_error, Error::IoError(_)));
        assert_eq!(core_error.to_string(), "disk full");
    }

    #[test]
    fn test_from_parse_level_filter_error() {
        let error = LevelFilter::from_str("not-a-level").expect_err("expected parse error");
        let core_error = Error::from(error);
        assert!(matches!(core_error, Error::Configuration(_)));
        assert_ne!(core_error.to_string(), "");
    }

    #[test]
    fn test_error_display() {
        assert_eq!(
            Error::InvalidDuration("bad duration".to_string()).to_string(),
            "bad duration"
        );
        assert_eq!(
            Error::InvalidProfileName("bad name".to_string()).to_string(),
            "bad name"
        );
        assert_eq!(
            Error::Keystore("keystore failed".to_string()).to_string(),
            "keystore failed"
        );
        assert_eq!(
            Error::MissingSecret("missing secret".to_string()).to_string(),
            "missing secret"
        );
        assert_eq!(
            Error::ProfileNotFound("missing profile".to_string()).to_string(),
            "missing profile"
        );
    }
}
