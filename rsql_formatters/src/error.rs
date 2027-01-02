/// Result type alias using [`Error`].
pub type Result<T, E = Error> = core::result::Result<T, E>;

/// Errors that can occur while formatting query or execution results.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Driver error.
    #[error(transparent)]
    DriverError(#[from] rsql_drivers::Error),
    /// IO error.
    #[error("{0}")]
    IoError(String),
    /// Error when parsing an integer.
    #[error(transparent)]
    TryFromIntError(#[from] std::num::TryFromIntError),
    /// Error when an unknown format is specified.
    #[error("unknown format [{format}]")]
    UnknownFormat {
        /// The unrecognized format name.
        format: String,
    },
}

#[cfg(any(feature = "csv", feature = "sqlite", feature = "tsv"))]
/// Converts a [`csv::Error`] into an [`IoError`](Error::IoError).
impl From<csv::Error> for Error {
    fn from(error: csv::Error) -> Self {
        Self::IoError(error.to_string())
    }
}

#[cfg(any(feature = "html", feature = "xml"))]
/// Converts a [`quick_xml::Error`] into an [`IoError`](Error::IoError).
impl From<quick_xml::Error> for Error {
    fn from(error: quick_xml::Error) -> Self {
        Self::IoError(error.to_string())
    }
}

#[cfg(any(feature = "columnar", feature = "json", feature = "jsonl"))]
/// Converts a [`serde_json::Error`] into an [`IoError`](Error::IoError).
impl From<serde_json::Error> for Error {
    fn from(error: serde_json::Error) -> Self {
        Self::IoError(error.to_string())
    }
}

#[cfg(feature = "yaml")]
/// Converts a [`serde_saphyr::Error`] into an [`IoError`](Error::IoError).
impl From<serde_saphyr::Error> for Error {
    fn from(error: serde_saphyr::Error) -> Self {
        Self::IoError(error.to_string())
    }
}

#[cfg(feature = "yaml")]
/// Converts a [`serde_saphyr::ser::Error`] into an [`IoError`](Error::IoError).
impl From<serde_saphyr::ser::Error> for Error {
    fn from(error: serde_saphyr::ser::Error) -> Self {
        Self::IoError(error.to_string())
    }
}

/// Converts a [`std::io::Error`] into an [`IoError`](Error::IoError).
impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Self::IoError(error.to_string())
    }
}

#[cfg(not(target_family = "wasm"))]
impl From<syntect::Error> for Error {
    fn from(error: syntect::Error) -> Self {
        Self::IoError(error.to_string())
    }
}

/// Convert [`utf8 errors`](std::string::FromUtf8Error) to [`IoError`](Error::IoError).
impl From<std::string::FromUtf8Error> for Error {
    fn from(error: std::string::FromUtf8Error) -> Self {
        Self::IoError(error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(any(feature = "html", feature = "xml"))]
    use quick_xml::Error::IllFormed;
    #[cfg(any(feature = "html", feature = "xml"))]
    use quick_xml::errors::IllFormedError::UnmatchedEndTag;
    use test_log::test;

    #[cfg(any(feature = "csv", feature = "sqlite", feature = "tsv"))]
    #[test]
    fn test_csv_error() {
        let std_io_error = std::io::Error::other("test");
        let csv_error = csv::Error::from(std_io_error);
        let io_error = Error::from(csv_error);
        assert_eq!(io_error.to_string(), "test");
    }

    #[cfg(any(feature = "html", feature = "xml"))]
    #[test]
    fn test_quick_xml_error() {
        let error = IllFormed(UnmatchedEndTag("test".to_string()));
        let io_error = Error::from(error);
        assert_eq!(io_error.to_string(), "ill-formed XML");
    }

    #[cfg(any(feature = "columnar", feature = "json", feature = "jsonl"))]
    #[test]
    fn test_serde_json_error() {
        let serde_json_error = serde_json::from_str::<String>(">").unwrap_err();
        let io_error = Error::from(serde_json_error);
        assert_eq!(io_error.to_string(), "expected value at line 1 column 1");
    }

    #[cfg(feature = "yaml")]
    #[test]
    fn test_serde_saphyr_error() {
        let serde_saphyr_error = serde_saphyr::from_str::<String>("\"unterminated").unwrap_err();
        let message = serde_saphyr_error.to_string();
        let io_error = Error::from(serde_saphyr_error);
        assert!(matches!(io_error, Error::IoError(_)));
        assert_eq!(io_error.to_string(), message);

        let ser_error = serde_saphyr::ser::Error::Message {
            msg: "ser failure".to_string(),
        };
        let ser_io_error = Error::from(ser_error);
        assert!(matches!(ser_io_error, Error::IoError(_)));
    }

    #[test]
    fn test_std_io_error() {
        let error = std::io::Error::other("test");
        let io_error = Error::from(error);
        assert_eq!(io_error.to_string(), "test");
    }

    #[test]
    fn test_from_utf8_error() {
        let invalid_utf8: Vec<u8> = vec![0, 159, 146, 150];
        let utf8_error = String::from_utf8(invalid_utf8).unwrap_err();
        let error = Error::from(utf8_error);
        assert_eq!(
            error.to_string(),
            "invalid utf-8 sequence of 1 bytes from index 1"
        );
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn highlighting_errors_keep_the_diagnostic() {
        let error = syntect::Error::Io(std::io::Error::other("syntax unavailable"));
        let message = error.to_string();
        assert!(matches!(Error::from(error), Error::IoError(text) if text == message));
    }
}
