#![cfg_attr(doc, doc = include_str!("../README.md"))]
#![cfg_attr(
    test,
    expect(
        clippy::panic_in_result_fn,
        reason = "test assertions intentionally panic when verification fails"
    )
)]

mod auth;
mod config;
mod connection;
mod convert;
mod metadata;
mod results;

pub use connection::{Connection, Driver};
pub use results::{BigQueryQueryResult, BigQueryRow};
