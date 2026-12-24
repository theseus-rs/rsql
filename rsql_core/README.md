# `rsql_core`

[![Documentation](https://docs.rs/rsql_core/badge.svg)](https://docs.rs/rsql_core)
[![Code Coverage](https://codecov.io/gh/theseus-rs/rsql/branch/main/graph/badge.svg)](https://codecov.io/gh/theseus-rs/rsql)
[![Latest version](https://img.shields.io/crates/v/rsql_core.svg)](https://crates.io/crates/rsql_core)
[![License](https://img.shields.io/crates/l/rsql_core)](https://github.com/theseus-rs/rsql#license)
[![Semantic Versioning](https://img.shields.io/badge/%E2%9A%99%EF%B8%8F_SemVer-2.0.0-blue)](https://semver.org/spec/v2.0.0.html)

`rsql_core` is a library for configuring command-line SQL interfaces.

## Overview

This crate provides `Configuration` and `ConfigurationBuilder` for loading TOML configuration files
(such as `~/.rsql/rsql.toml`), applying environment variable overrides, detecting terminal color
themes and locales, and initializing file-based tracing and progress-bar subscribers.
