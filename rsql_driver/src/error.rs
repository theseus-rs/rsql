/// Result type alias using [`Error`].
pub type Result<T, E = Error> = core::result::Result<T, E>;

/// Errors that can occur when using a database driver.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Connection establishment, transport, or lifecycle failure.
    #[error("{0}")]
    Connection(String),
    /// Query or statement execution failure from the backend database.
    #[error("{message}")]
    Query {
        /// Error message returned by the backend.
        message: String,
        /// Optional SQLSTATE error code (e.g. `"23505"`).
        sqlstate: Option<String>,
        /// Whether retrying the operation may succeed.
        retryable: bool,
    },
    /// Row or column decoding error (type mismatch, missing column, out of bounds).
    #[error("{0}")]
    Decode(String),
    /// Data type conversion error.
    #[error("{0}")]
    ConversionError(String),
    /// Timed out waiting to acquire a connection from a pool.
    #[error("{0}")]
    PoolTimeout(String),
    /// Query execution was cancelled or timed out.
    #[error("{0}")]
    Cancelled(String),
    /// Error when a driver for an identifier is not found.
    #[error("driver not found for: {0}")]
    DriverNotFound(String),
    /// Error from the inflector library.
    #[cfg(feature = "metadata-inference")]
    #[error(transparent)]
    InflectionError(#[from] i18n_inflector::Error),
    /// Error parsing a URL.
    #[error("{0}")]
    InvalidUrl(String),
    /// IO error.
    #[error("{0}")]
    IoError(String),
    /// Error when parsing an integer.
    #[error(transparent)]
    TryFromIntError(#[from] std::num::TryFromIntError),
    /// Error when a column type is not supported.
    #[error("column type [{column_type}] is not supported for column [{column_name}]")]
    UnsupportedColumnType {
        /// The name of the column.
        column_name: String,
        /// The unsupported data type of the column.
        column_type: String,
    },
}

impl Error {
    /// Creates a [`Error::Connection`] error.
    pub fn connection(message: impl Into<String>) -> Self {
        Self::Connection(message.into())
    }

    /// Creates a [`Error::Query`] error without a SQLSTATE.
    pub fn query(message: impl Into<String>) -> Self {
        Self::Query {
            message: message.into(),
            sqlstate: None,
            retryable: false,
        }
    }

    /// Creates a [`Error::Query`] error with optional SQLSTATE and retryability flag.
    pub fn query_with_state(
        message: impl Into<String>,
        sqlstate: Option<String>,
        retryable: bool,
    ) -> Self {
        Self::Query {
            message: message.into(),
            sqlstate,
            retryable,
        }
    }

    /// Creates a [`Error::Decode`] error.
    pub fn decode(message: impl Into<String>) -> Self {
        Self::Decode(message.into())
    }

    /// Returns `true` if this error represents a transient condition where retrying may succeed.
    #[must_use]
    pub const fn is_retryable(&self) -> bool {
        match self {
            Self::Connection(_) | Self::PoolTimeout(_) => true,
            Self::Query { retryable, .. } => *retryable,
            _ => false,
        }
    }

    /// Returns the SQLSTATE code associated with this error, if present.
    #[must_use]
    pub fn sqlstate(&self) -> Option<&str> {
        match self {
            Self::Query { sqlstate, .. } => sqlstate.as_deref(),
            _ => None,
        }
    }
}

/// Converts a [`jiff::Error`] into a [`ConversionError`](Error::ConversionError).
impl From<jiff::Error> for Error {
    fn from(error: jiff::Error) -> Self {
        Self::ConversionError(error.to_string())
    }
}

/// Converts a [`std::io::Error`] into an [`IoError`](Error::IoError).
impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Self::IoError(error.to_string())
    }
}

/// Convert [`utf8 errors`](std::string::FromUtf8Error) to [`IoError`](Error::IoError).
impl From<std::string::FromUtf8Error> for Error {
    fn from(error: std::string::FromUtf8Error) -> Self {
        Self::IoError(error.to_string())
    }
}

/// Convert [`utf8 errors`](std::str::Utf8Error) to [`Decode`](Error::Decode).
impl From<std::str::Utf8Error> for Error {
    fn from(error: std::str::Utf8Error) -> Self {
        Self::Decode(error.to_string())
    }
}

/// Converts a [`url::ParseError`] into an [`InvalidUrl`](Error::InvalidUrl).
impl From<url::ParseError> for Error {
    fn from(error: url::ParseError) -> Self {
        Self::InvalidUrl(error.to_string())
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn test_jiff_error() {
        let error = jiff::civil::Time::new(42, 0, 0, 0).expect_err("conversion error");
        let conversion_error = Error::from(error);

        assert_eq!(
            conversion_error.to_string(),
            "parameter 'hour' is not in the required range of 0..=23"
        );
    }

    #[test]
    fn test_from_std_io_error() {
        let error = std::io::Error::other("test");
        let io_error = Error::from(error);

        assert_eq!(io_error.to_string(), "test");
    }

    #[test]
    fn test_from_utf8_error() {
        let invalid_utf8: Vec<u8> = vec![0, 159, 146, 150];
        let utf8_error = String::from_utf8(invalid_utf8).expect_err("expected FromUtf8Error");
        let error = Error::from(utf8_error);
        assert_eq!(
            error.to_string(),
            "invalid utf-8 sequence of 1 bytes from index 1"
        );
    }

    #[test]
    fn test_from_url_parse_error() {
        let error = url::ParseError::EmptyHost;
        let io_error = Error::from(error);

        assert_eq!(io_error.to_string(), "empty host");
    }

    #[test]
    fn test_structured_error_helpers() {
        let conn_err = Error::connection("disconnected");
        assert!(conn_err.is_retryable());
        assert_eq!(conn_err.sqlstate(), None);
        assert_eq!(conn_err.to_string(), "disconnected");

        let query_err = Error::query("syntax error");
        assert!(!query_err.is_retryable());
        assert_eq!(query_err.sqlstate(), None);
        assert_eq!(query_err.to_string(), "syntax error");

        let err = Error::query_with_state("deadlock", Some("40P01".to_string()), true);
        assert!(err.is_retryable());
        assert_eq!(err.sqlstate(), Some("40P01"));
        assert_eq!(err.to_string(), "deadlock");

        let non_retryable_query =
            Error::query_with_state("unique", Some("23505".to_string()), false);
        assert!(!non_retryable_query.is_retryable());
        assert_eq!(non_retryable_query.sqlstate(), Some("23505"));

        let decode = Error::decode("bad int");
        assert!(!decode.is_retryable());
        assert_eq!(decode.sqlstate(), None);
        assert_eq!(decode.to_string(), "bad int");

        let timeout = Error::PoolTimeout("pool exhausted".to_string());
        assert!(timeout.is_retryable());
        assert_eq!(timeout.sqlstate(), None);
        assert_eq!(timeout.to_string(), "pool exhausted");

        let cancelled = Error::Cancelled("cancelled".to_string());
        assert!(!cancelled.is_retryable());
        assert_eq!(cancelled.to_string(), "cancelled");

        let not_found = Error::DriverNotFound("unknown".to_string());
        assert!(!not_found.is_retryable());
        assert_eq!(not_found.to_string(), "driver not found for: unknown");

        let unsupported = Error::UnsupportedColumnType {
            column_name: "col".to_string(),
            column_type: "BLOBX".to_string(),
        };
        assert!(!unsupported.is_retryable());
        assert_eq!(
            unsupported.to_string(),
            "column type [BLOBX] is not supported for column [col]"
        );
    }

    #[test]
    fn test_from_str_utf8_and_try_from_int_errors() {
        let bad_bytes = vec![0xffu8, 0xfeu8];
        let utf8_err = std::str::from_utf8(&bad_bytes).expect_err("expected Utf8Error");
        let err = Error::from(utf8_err);
        assert!(matches!(err, Error::Decode(_)));
        assert!(!err.is_retryable());

        let int_err = u8::try_from(-1i8).expect_err("expected TryFromIntError");
        let err = Error::from(int_err);
        assert!(matches!(err, Error::TryFromIntError(_)));
        assert!(!err.is_retryable());
    }
}
