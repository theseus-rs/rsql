#![cfg_attr(doc, doc = include_str!("../README.md"))]

#[macro_use]
extern crate rust_i18n;

pub mod configuration;

pub use configuration::{Configuration, ConfigurationBuilder, EchoMode, EditMode};

use rust_i18n::i18n;

i18n!("locales", fallback = "en");
