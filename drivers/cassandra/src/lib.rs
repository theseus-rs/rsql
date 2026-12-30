#![cfg_attr(doc, doc = include_str!("../README.md"))]
#![cfg_attr(
    test,
    expect(
        clippy::panic_in_result_fn,
        reason = "test assertions intentionally panic when verification fails"
    )
)]

mod driver;

pub use driver::{Connection, Driver};
pub use rsql_driver_scylladb::{
    ScyllaQueryResult as CassandraQueryResult, ScyllaRow as CassandraRow,
};
