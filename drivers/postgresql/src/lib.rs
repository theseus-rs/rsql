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

pub use driver::{Connection, Driver, PostgreSqlTransaction};
pub use metadata::get_metadata;
pub use results::{PgRowView, PostgreSqlQueryResult};
