#![cfg_attr(doc, doc = include_str!("../README.md"))]

mod driver;

pub use driver::{Driver, connect_http};
