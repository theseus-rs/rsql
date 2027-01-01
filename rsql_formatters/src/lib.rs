#![cfg_attr(doc, doc = include_str!("../README.md"))]
#![cfg_attr(
    test,
    expect(
        clippy::panic_in_result_fn,
        reason = "test assertions intentionally panic when verification fails"
    )
)]

#[macro_use]
extern crate rust_i18n;

#[cfg(feature = "ascii")]
mod ascii;
#[cfg(feature = "columnar")]
mod columnar;
#[cfg(feature = "csv")]
mod csv;
#[cfg(any(feature = "csv", feature = "sqlite", feature = "tsv"))]
mod delimited;
mod error;
#[cfg(feature = "expanded")]
mod expanded;
mod footer;
mod formatter;
#[cfg(not(target_family = "wasm"))]
mod highlighter;
#[cfg(feature = "html")]
mod html;
#[cfg(any(feature = "json", feature = "jsonl"))]
mod json;
#[cfg(any(feature = "json", feature = "jsonl", feature = "columnar"))]
mod json_writer;
#[cfg(feature = "jsonl")]
mod jsonl;
#[cfg(feature = "markdown")]
mod markdown;
#[cfg(feature = "plain")]
mod plain;
#[cfg(feature = "psql")]
mod psql;
#[cfg(feature = "sqlite")]
mod sqlite;
#[cfg(any(
    feature = "ascii",
    feature = "markdown",
    feature = "plain",
    feature = "psql",
    feature = "unicode"
))]
mod table;
mod truncate;
#[cfg(feature = "tsv")]
mod tsv;
#[cfg(feature = "unicode")]
mod unicode;
/// Output writers for directing formatted results to stdout, stderr, files, memory, or the
/// clipboard.
pub mod writers;
#[cfg(feature = "xml")]
mod xml;
#[cfg(feature = "yaml")]
mod yaml;

pub use error::{Error, Result};
pub use formatter::{Formatter, FormatterManager, FormatterOptions, Results};
#[cfg(not(target_family = "wasm"))]
pub use highlighter::Highlighter;

use rust_i18n::i18n;
use std::borrow::Cow;

i18n!("locales", fallback = "en");

/// Returns the list of available locale codes.
#[must_use]
pub fn available_locales() -> Vec<Cow<'static, str>> {
    available_locales!()
}

#[cfg(test)]
#[test]
fn translations_support_namespaced_extensions_and_fallbacks() {
    static EXTENSION: std::sync::LazyLock<rust_i18n::SimpleBackend> =
        std::sync::LazyLock::new(|| {
            let mut backend = rust_i18n::SimpleBackend::new();
            backend.add_translations(
                "en".into(),
                std::collections::HashMap::from([("extra.test_message".into(), "Example".into())]),
            );
            backend
        });
    _rust_i18n_extend(&*EXTENSION, "extra");
    assert_eq!(_rust_i18n_translate("en-US", "test_message"), "Example");
    assert_eq!(_rust_i18n_translate("xx", "test_message"), "Example");
    assert!(_rust_i18n_try_translate("en", "expanded_record").is_some());
    assert_eq!(_rust_i18n_translate("xx", "unknown_key"), "xx.unknown_key");
    assert!(
        _rust_i18n_available_locales()
            .iter()
            .any(|locale| locale == "en")
    );
}
