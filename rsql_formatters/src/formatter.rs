use crate::error::Result;
use crate::writers::Output;
use async_trait::async_trait;
use rsql_drivers::{BoxQueryResult, ValueFormatter};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fmt::Debug;
use std::time::Duration;

#[cfg(any(
    feature = "ascii",
    feature = "expanded",
    feature = "markdown",
    feature = "plain",
    feature = "psql",
    feature = "unicode"
))]
thread_local! {
    static VALUE_FORMATTER_CACHE: RefCell<Option<(String, ValueFormatter)>> = const { RefCell::new(None) };
}

thread_local! {
    static INTEGER_FORMATTER_CACHE: RefCell<Option<(String, ValueFormatter)>> = const { RefCell::new(None) };
}

/// Runs `f` with a thread-local cached [`ValueFormatter`] for `locale` without holding a
/// `!Send` formatter across `.await` points.
#[cfg(any(
    feature = "ascii",
    feature = "expanded",
    feature = "markdown",
    feature = "plain",
    feature = "psql",
    feature = "unicode"
))]
pub(crate) fn with_value_formatter<R>(
    locale: &str,
    f: impl FnOnce(&ValueFormatter) -> R,
) -> Result<R> {
    VALUE_FORMATTER_CACHE.with(|cache| {
        let mut guard = cache.borrow_mut();
        let needs_init = guard
            .as_ref()
            .is_none_or(|(cached_locale, _)| cached_locale != locale);
        if needs_init {
            let formatter = ValueFormatter::new(locale)?;
            *guard = Some((locale.to_string(), formatter));
        }
        let Some((_, formatter)) = guard.as_ref() else {
            return Err(crate::Error::IoError(anyhow::anyhow!(
                "value formatter cache not initialized"
            )));
        };
        Ok(f(formatter))
    })
}

/// Runs `f` with a thread-local cached integer-only [`ValueFormatter`] for `locale`.
pub(crate) fn with_integer_formatter<R>(
    locale: &str,
    f: impl FnOnce(&ValueFormatter) -> R,
) -> Result<R> {
    INTEGER_FORMATTER_CACHE.with(|cache| {
        let mut guard = cache.borrow_mut();
        let needs_init = guard
            .as_ref()
            .is_none_or(|(cached_locale, _)| cached_locale != locale);
        if needs_init {
            let formatter = ValueFormatter::integer_only(locale)?;
            *guard = Some((locale.to_string(), formatter));
        }
        let Some((_, formatter)) = guard.as_ref() else {
            return Err(crate::Error::IoError(anyhow::anyhow!(
                "integer formatter cache not initialized"
            )));
        };
        Ok(f(formatter))
    })
}

/// Options for formatters.
#[derive(Debug)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "formatter options mirror independent boolean display toggles"
)]
pub struct FormatterOptions {
    /// Whether to display the number of modified rows for DML statements.
    pub changes: bool,
    /// Whether ANSI color highlighting is enabled.
    pub color: bool,
    /// The elapsed execution duration to display in the footer.
    pub elapsed: Duration,
    /// Whether to display the result footer.
    pub footer: bool,
    /// Whether to display column headers.
    pub header: bool,
    /// The locale code used for formatting numbers, labels, and footers.
    pub locale: String,
    /// Maximum byte length for individual cell values (`0` means no truncation).
    pub max_cell_bytes: usize,
    /// Whether to display the number of returned rows in the footer.
    pub rows: bool,
    /// The syntax-highlighting color theme name.
    pub theme: String,
    /// Whether to display the elapsed execution time in the footer.
    pub timer: bool,
}

impl Default for FormatterOptions {
    fn default() -> Self {
        Self {
            changes: true,
            color: true,
            elapsed: Duration::default(),
            footer: true,
            header: true,
            locale: "en".to_string(),
            max_cell_bytes: 0,
            rows: true,
            theme: "Solarized (dark)".to_string(),
            timer: true,
        }
    }
}

/// Results from a query or execute, borrowing the connection lifetime `'a` for streaming results.
#[derive(Debug)]
pub enum Results<'a> {
    /// Streaming rows returned by a query statement.
    Query(BoxQueryResult<'a>),
    /// Number of rows affected by a non-query statement.
    Execute(u64),
}

impl Results<'_> {
    /// Returns `true` if this result is a [`Results::Query`] variant.
    #[must_use]
    pub const fn is_query(&self) -> bool {
        matches!(self, Self::Query(_))
    }

    /// Returns `true` if this result is a [`Results::Execute`] variant.
    #[must_use]
    pub const fn is_execute(&self) -> bool {
        matches!(self, Self::Execute(_))
    }

    /// Returns `true` if this result was truncated by a row limit.
    #[must_use]
    pub fn is_truncated(&self) -> bool {
        match self {
            Self::Query(query_result) => query_result.truncated(),
            Self::Execute(_) => false,
        }
    }
}

/// Formats query and execution [`Results`] into a specific output representation.
#[async_trait]
pub trait Formatter: Debug + Send + Sync {
    /// Returns the unique name used to select this formatter (e.g. `"psql"`, `"json"`).
    fn identifier(&self) -> &'static str;

    /// Formats `results` according to `options` and writes the output to `output`.
    ///
    /// # Errors
    ///
    /// Returns an error if reading results or writing formatted output fails.
    async fn format<'a>(
        &self,
        options: &FormatterOptions,
        results: &mut Results<'a>,
        output: &mut Output,
    ) -> Result<()>;
}

/// Manages available formatters.
#[derive(Debug)]
pub struct FormatterManager {
    formats: BTreeMap<&'static str, Box<dyn Formatter>>,
}

impl FormatterManager {
    /// Create a new instance of the `FormatterManager` with the specified formatters.
    #[must_use]
    pub fn new<const N: usize>(formatters: [Box<dyn Formatter>; N]) -> Self {
        Self {
            formats: formatters
                .into_iter()
                .map(|formatter| (formatter.identifier(), formatter))
                .collect(),
        }
    }

    /// Get a formatter by name.
    #[must_use]
    pub fn get(&self, identifier: &str) -> Option<&dyn Formatter> {
        self.formats.get(identifier).map(AsRef::as_ref)
    }

    /// Get an iterator over the available formatters.
    pub fn iter(&self) -> impl Iterator<Item = &dyn Formatter> {
        self.formats.values().map(AsRef::as_ref)
    }
}

/// Default implementation for the `FormatterManager`.
impl Default for FormatterManager {
    fn default() -> Self {
        Self::new([
            #[cfg(feature = "ascii")]
            Box::new(crate::ascii::Formatter),
            #[cfg(feature = "columnar")]
            Box::new(crate::columnar::Formatter),
            #[cfg(feature = "csv")]
            Box::new(crate::csv::Formatter),
            #[cfg(feature = "expanded")]
            Box::new(crate::expanded::Formatter),
            #[cfg(feature = "html")]
            Box::new(crate::html::Formatter),
            #[cfg(feature = "json")]
            Box::new(crate::json::Formatter),
            #[cfg(feature = "jsonl")]
            Box::new(crate::jsonl::Formatter),
            #[cfg(feature = "markdown")]
            Box::new(crate::markdown::Formatter),
            #[cfg(feature = "plain")]
            Box::new(crate::plain::Formatter),
            #[cfg(feature = "psql")]
            Box::new(crate::psql::Formatter),
            #[cfg(feature = "sqlite")]
            Box::new(crate::sqlite::Formatter),
            #[cfg(feature = "tsv")]
            Box::new(crate::tsv::Formatter),
            #[cfg(feature = "unicode")]
            Box::new(crate::unicode::Formatter),
            #[cfg(feature = "xml")]
            Box::new(crate::xml::Formatter),
            #[cfg(feature = "yaml")]
            Box::new(crate::yaml::Formatter),
        ])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsql_drivers::MemoryQueryResult;

    #[test]
    fn test_results_is_query() {
        let query_results = Box::pin(MemoryQueryResult::default());
        assert!(Results::Query(query_results).is_query());
    }

    #[test]
    fn test_results_is_execute() {
        assert!(Results::Execute(42).is_execute());
    }

    #[cfg(feature = "unicode")]
    #[test]
    fn test_format_manager() {
        let formatter = crate::unicode::Formatter;

        let formatter_manager = FormatterManager::new([Box::new(formatter)]);

        assert_eq!(formatter_manager.formats.len(), 1);
        let result = formatter_manager.get("unicode");
        assert!(result.is_some());

        let mut format_count = 0;
        formatter_manager.iter().for_each(|_command| {
            format_count += 1;
        });
        assert_eq!(format_count, 1);
    }

    #[test]
    fn test_format_manager_default() {
        let formatters = FormatterManager::default();
        let formatter_count = 0;

        #[cfg(feature = "ascii")]
        let formatter_count = formatter_count + 1;
        #[cfg(feature = "columnar")]
        let formatter_count = formatter_count + 1;
        #[cfg(feature = "csv")]
        let formatter_count = formatter_count + 1;
        #[cfg(feature = "expanded")]
        let formatter_count = formatter_count + 1;
        #[cfg(feature = "html")]
        let formatter_count = formatter_count + 1;
        #[cfg(feature = "json")]
        let formatter_count = formatter_count + 1;
        #[cfg(feature = "jsonl")]
        let formatter_count = formatter_count + 1;
        #[cfg(feature = "markdown")]
        let formatter_count = formatter_count + 1;
        #[cfg(feature = "plain")]
        let formatter_count = formatter_count + 1;
        #[cfg(feature = "psql")]
        let formatter_count = formatter_count + 1;
        #[cfg(feature = "sqlite")]
        let formatter_count = formatter_count + 1;
        #[cfg(feature = "tsv")]
        let formatter_count = formatter_count + 1;
        #[cfg(feature = "unicode")]
        let formatter_count = formatter_count + 1;
        #[cfg(feature = "xml")]
        let formatter_count = formatter_count + 1;
        #[cfg(feature = "yaml")]
        let formatter_count = formatter_count + 1;

        assert_eq!(formatters.formats.len(), formatter_count);
    }
}
