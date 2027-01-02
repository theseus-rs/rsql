use std::fmt;

/// Result type alias using [`Error`].
pub type Result<T, E = Error> = core::result::Result<T, E>;

/// Categorized error details stored inside a boxed [`Error`].
#[derive(Debug, thiserror::Error)]
pub enum ErrorKind {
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

/// Compact, pointer-sized error type for database drivers (`size_of::<Error>() == size_of::<usize>()`).
///
/// Boxing [`ErrorKind`] keeps `Result<T>` small on every hot row/column/cursor path (for example,
/// `Result<()>` is 8 bytes and `Result<i64>` is 16 bytes instead of 64 bytes).
#[derive(Debug)]
pub struct Error(Box<ErrorKind>);

// Compile-time guarantee that `Error` remains pointer-sized so `Result<T>` stays compact.
const _: () = assert!(size_of::<Error>() == size_of::<usize>());

impl Error {
    /// Creates a new [`Error`] wrapping `kind`.
    #[cold]
    #[inline(never)]
    #[must_use]
    pub fn new(kind: ErrorKind) -> Self {
        Self(Box::new(kind))
    }

    /// Returns a reference to the categorized [`ErrorKind`].
    #[must_use]
    pub fn kind(&self) -> &ErrorKind {
        &self.0
    }

    /// Consumes this error and returns the inner [`ErrorKind`].
    #[must_use]
    pub fn into_kind(self) -> ErrorKind {
        *self.0
    }

    /// Maps a backend error to [`ErrorKind::Connection`], preserving its message.
    #[cold]
    pub fn connection_from(error: impl fmt::Display) -> Self {
        Self::connection(error.to_string())
    }

    /// Creates a [`ErrorKind::Connection`] error.
    #[cold]
    pub fn connection(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Connection(message.into()))
    }

    /// Creates a [`ErrorKind::Query`] error without a SQLSTATE.
    #[cold]
    pub fn query(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Query {
            message: message.into(),
            sqlstate: None,
            retryable: false,
        })
    }

    /// Creates a [`ErrorKind::Query`] error with optional SQLSTATE and retryability flag.
    #[cold]
    pub fn query_with_state(
        message: impl Into<String>,
        sqlstate: Option<String>,
        retryable: bool,
    ) -> Self {
        Self::new(ErrorKind::Query {
            message: message.into(),
            sqlstate,
            retryable,
        })
    }

    /// Maps a backend error to [`ErrorKind::Decode`], preserving its message.
    #[cold]
    pub fn decode_from(error: impl fmt::Display) -> Self {
        Self::decode(error.to_string())
    }

    /// Creates a [`ErrorKind::Decode`] error.
    #[cold]
    pub fn decode(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Decode(message.into()))
    }

    /// Creates a [`ErrorKind::ConversionError`] error.
    #[cold]
    pub fn conversion(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::ConversionError(message.into()))
    }

    /// Creates a [`ErrorKind::PoolTimeout`] error.
    #[cold]
    pub fn pool_timeout(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::PoolTimeout(message.into()))
    }

    /// Creates a [`ErrorKind::Cancelled`] error.
    #[cold]
    pub fn cancelled(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Cancelled(message.into()))
    }

    /// Creates a [`ErrorKind::DriverNotFound`] error.
    #[cold]
    pub fn driver_not_found(identifier: impl Into<String>) -> Self {
        Self::new(ErrorKind::DriverNotFound(identifier.into()))
    }

    /// Creates a [`ErrorKind::InvalidUrl`] error.
    #[cold]
    pub fn invalid_url(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::InvalidUrl(message.into()))
    }

    /// Maps a backend conversion failure, preserving its message.
    #[cold]
    pub fn conversion_from(error: impl fmt::Display) -> Self {
        Self::conversion(error.to_string())
    }

    /// Maps a backend error to [`ErrorKind::IoError`], preserving its message.
    #[cold]
    pub fn io_from(error: impl fmt::Display) -> Self {
        Self::io(error.to_string())
    }

    /// Creates a [`ErrorKind::IoError`] error.
    #[cold]
    pub fn io(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::IoError(message.into()))
    }

    /// Creates a [`ErrorKind::UnsupportedColumnType`] error.
    #[cold]
    pub fn unsupported_column_type(
        column_name: impl Into<String>,
        column_type: impl Into<String>,
    ) -> Self {
        Self::new(ErrorKind::UnsupportedColumnType {
            column_name: column_name.into(),
            column_type: column_type.into(),
        })
    }

    /// Returns `true` if this error represents a transient condition where retrying may succeed.
    #[must_use]
    pub fn is_retryable(&self) -> bool {
        match self.0.as_ref() {
            ErrorKind::Connection(_) | ErrorKind::PoolTimeout(_) => true,
            ErrorKind::Query { retryable, .. } => *retryable,
            _ => false,
        }
    }

    /// Returns the SQLSTATE code associated with this error, if present.
    #[must_use]
    pub fn sqlstate(&self) -> Option<&str> {
        match self.0.as_ref() {
            ErrorKind::Query { sqlstate, .. } => sqlstate.as_deref(),
            _ => None,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.0.source()
    }
}

impl From<ErrorKind> for Error {
    #[cold]
    fn from(kind: ErrorKind) -> Self {
        Self::new(kind)
    }
}

#[cfg(feature = "metadata-inference")]
impl From<i18n_inflector::Error> for Error {
    #[cold]
    fn from(error: i18n_inflector::Error) -> Self {
        Self::new(ErrorKind::InflectionError(error))
    }
}

impl From<std::num::TryFromIntError> for Error {
    #[cold]
    fn from(error: std::num::TryFromIntError) -> Self {
        Self::new(ErrorKind::TryFromIntError(error))
    }
}

/// Converts a [`jiff::Error`] into a [`ConversionError`](ErrorKind::ConversionError).
impl From<jiff::Error> for Error {
    #[cold]
    fn from(error: jiff::Error) -> Self {
        Self::conversion(error.to_string())
    }
}

/// Converts a [`std::io::Error`] into an [`IoError`](ErrorKind::IoError).
impl From<std::io::Error> for Error {
    #[cold]
    fn from(error: std::io::Error) -> Self {
        Self::io(error.to_string())
    }
}

/// Convert [`utf8 errors`](std::string::FromUtf8Error) to [`IoError`](ErrorKind::IoError).
impl From<std::string::FromUtf8Error> for Error {
    #[cold]
    fn from(error: std::string::FromUtf8Error) -> Self {
        Self::io(error.to_string())
    }
}

/// Convert [`utf8 errors`](std::str::Utf8Error) to [`Decode`](ErrorKind::Decode).
impl From<std::str::Utf8Error> for Error {
    #[cold]
    fn from(error: std::str::Utf8Error) -> Self {
        Self::decode(error.to_string())
    }
}

/// Converts a [`url::ParseError`] into an [`InvalidUrl`](ErrorKind::InvalidUrl).
impl From<url::ParseError> for Error {
    #[cold]
    fn from(error: url::ParseError) -> Self {
        Self::invalid_url(error.to_string())
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[cfg(feature = "metadata-inference")]
    #[test]
    fn test_inflection_error() {
        let error = Error::from(i18n_inflector::Error::EmptyLemma);
        assert!(matches!(
            error.kind(),
            ErrorKind::InflectionError(i18n_inflector::Error::EmptyLemma)
        ));
    }

    #[test]
    fn test_error_size_is_pointer_sized() {
        assert_eq!(size_of::<Error>(), size_of::<usize>());
        assert_eq!(size_of::<Result<()>>(), size_of::<usize>());
        assert!(size_of::<Result<i64>>() <= 16);
    }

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
        assert!(matches!(conn_err.kind(), ErrorKind::Connection(_)));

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
        assert!(matches!(decode.into_kind(), ErrorKind::Decode(_)));
    }

    #[test]
    fn test_additional_error_helpers() {
        let timeout = Error::pool_timeout("pool exhausted");
        assert!(timeout.is_retryable());
        assert_eq!(timeout.sqlstate(), None);
        assert_eq!(timeout.to_string(), "pool exhausted");

        let cancelled = Error::cancelled("cancelled");
        assert!(!cancelled.is_retryable());
        assert_eq!(cancelled.to_string(), "cancelled");

        let not_found = Error::driver_not_found("unknown");
        assert!(!not_found.is_retryable());
        assert_eq!(not_found.to_string(), "driver not found for: unknown");

        let unsupported = Error::unsupported_column_type("col", "BLOBX");
        assert!(!unsupported.is_retryable());
        assert_eq!(
            unsupported.to_string(),
            "column type [BLOBX] is not supported for column [col]"
        );

        let from_kind = Error::from(ErrorKind::InvalidUrl("bad".to_string()));
        assert!(matches!(from_kind.kind(), ErrorKind::InvalidUrl(_)));
    }

    #[test]
    fn test_from_str_utf8_and_try_from_int_errors() {
        let bad_bytes = vec![0xffu8, 0xfeu8];
        let utf8_err = std::str::from_utf8(&bad_bytes).expect_err("expected Utf8Error");
        let err = Error::from(utf8_err);
        assert!(matches!(err.kind(), ErrorKind::Decode(_)));

        let int_err = u8::try_from(-1i8).expect_err("expected TryFromIntError");
        let err = Error::from(int_err);
        assert!(matches!(err.kind(), ErrorKind::TryFromIntError(_)));
        assert!(std::error::Error::source(&err).is_none());
    }

    #[test]
    fn test_backend_error_mappings() {
        let error = std::io::Error::other("backend failure");
        assert_eq!(
            Error::conversion_from(&error).to_string(),
            Error::conversion("backend failure").to_string()
        );
        assert!(
            matches!(Error::io_from(&error).kind(), ErrorKind::IoError(msg) if msg == "backend failure")
        );
        assert!(
            matches!(Error::connection_from(&error).kind(), ErrorKind::Connection(msg) if msg == "backend failure")
        );
        assert!(
            matches!(Error::decode_from(&error).kind(), ErrorKind::Decode(msg) if msg == "backend failure")
        );
    }
}
