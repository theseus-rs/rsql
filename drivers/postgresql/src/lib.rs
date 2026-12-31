#![cfg_attr(doc, doc = include_str!("../README.md"))]
#![cfg_attr(
    test,
    expect(
        clippy::panic_in_result_fn,
        reason = "test assertions intentionally panic when verification fails"
    )
)]

mod driver;
mod metadata;
mod results;

pub use driver::{
    Connection, Driver, PostgreSqlTransaction, build_embedded_bootstrap_url,
    build_embedded_database_url, build_embedded_settings, sanitize_embedded_error,
    sanitize_embedded_error_with_secrets, stop_and_drop_embedded,
};
pub use metadata::get_metadata;
pub use results::{PgRowView, PostgreSqlQueryResult};
