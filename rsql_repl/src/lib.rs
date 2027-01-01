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

#[cfg(test)]
mod test_utils {
    use rsql_drivers::{BoxQueryResult, Connection, DriverManager, MockConnection, MockDriver};
    use std::sync::Arc;

    // Driver registration is process-wide. Use a single identifier so the
    // list seen by the .drivers test is independent of test execution order.
    pub(crate) fn register_test_driver() -> rsql_drivers::Result<&'static str> {
        let driver_identifier = "test-driver";
        let mut mock_driver = MockDriver::new();
        mock_driver
            .expect_identifier()
            .returning(|| driver_identifier);
        mock_driver.expect_supports_file_type().returning(|_| false);
        mock_driver.expect_connect().returning(|_| {
            let mut mock_connection = MockConnection::new();
            mock_connection.expect_close().returning(|| Ok(()));
            Ok(Box::new(mock_connection))
        });
        DriverManager::add(Arc::new(mock_driver))?;
        Ok(driver_identifier)
    }

    #[derive(Debug)]
    pub(crate) struct PendingConnection;

    impl Connection for PendingConnection {
        fn url(&self) -> &'static str {
            "pending://"
        }

        fn execute_refs<'c, 'p>(
            &'c mut self,
            _sql: &'p str,
            _params: &'p [rsql_drivers::ValueRef<'p>],
        ) -> rsql_drivers::BoxFuture<'p, rsql_drivers::Result<u64>>
        where
            'c: 'p,
        {
            Box::pin(std::future::pending())
        }

        fn query_refs<'c, 'p>(
            &'c mut self,
            _sql: &'p str,
            _params: &'p [rsql_drivers::ValueRef<'p>],
        ) -> rsql_drivers::BoxFuture<'p, rsql_drivers::Result<BoxQueryResult<'c>>>
        where
            'c: 'p,
        {
            Box::pin(std::future::pending())
        }
    }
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
    assert!(_rust_i18n_try_translate("en", "bail_command").is_some());
    assert_eq!(_rust_i18n_translate("xx", "unknown_key"), "xx.unknown_key");
    assert!(
        _rust_i18n_available_locales()
            .iter()
            .any(|locale| locale == "en")
    );
}

#[cfg(test)]
#[derive(Debug)]
struct ClosedOutput;

#[cfg(test)]
impl std::fmt::Display for ClosedOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("closed output")
    }
}

#[cfg(test)]
impl std::io::Write for ClosedOutput {
    fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
        Err(std::io::ErrorKind::BrokenPipe.into())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
impl writers::Writer for ClosedOutput {}
