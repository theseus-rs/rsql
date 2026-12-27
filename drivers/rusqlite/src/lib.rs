#![cfg_attr(doc, doc = include_str!("../README.md"))]
#![cfg_attr(
    test,
    expect(
        clippy::panic_in_result_fn,
        reason = "test assertions intentionally panic when verification fails"
    )
)]

mod driver;
mod local;
mod results;

pub use driver::{Connection, Driver, RusqliteTransaction};
pub use local::{
    LocalConnection, LocalQueryResult, LocalRusqliteRow, LocalStatement, LocalTransaction,
};
pub use results::RusqliteQueryResult;
