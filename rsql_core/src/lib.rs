#![cfg_attr(doc, doc = include_str!("../README.md"))]

/// Application configuration loading, builder, and runtime settings.
pub mod configuration;

pub use configuration::{Configuration, ConfigurationBuilder, EchoMode, EditMode};
