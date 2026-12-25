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

/// Built-in REPL commands and command management.
pub mod commands;
/// SQL statement and REPL command executors.
pub mod executors;
/// Interactive REPL shell, arguments, completion, and syntax highlighting.
pub mod shell;

pub use rsql_formatters::writers;

use rust_i18n::i18n;

i18n!("locales", fallback = "en");
