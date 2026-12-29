#![cfg_attr(doc, doc = include_str!("../README.md"))]
#![cfg_attr(
    test,
    expect(
        clippy::panic_in_result_fn,
        reason = "test assertions intentionally panic when verification fails"
    )
)]

mod driver;
mod results;
mod tls;

pub use driver::{Connection, Driver, PgTransaction};
pub use results::{PgRowView, PostgresQueryResult};
