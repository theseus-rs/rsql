# `rsql_driver_polars`

[![Documentation](https://docs.rs/rsql_driver_polars/badge.svg)](https://docs.rs/rsql_driver_polars)
[![Code Coverage](https://codecov.io/gh/theseus-rs/rsql/branch/main/graph/badge.svg)](https://codecov.io/gh/theseus-rs/rsql)
[![Latest version](https://img.shields.io/crates/v/rsql_driver_polars.svg)](https://crates.io/crates/rsql_driver_polars)
[![License](https://img.shields.io/crates/l/rsql_driver_polars)](https://github.com/theseus-rs/rsql#license)
[![Semantic Versioning](https://img.shields.io/badge/%E2%9A%99%EF%B8%8F_SemVer-2.0.0-blue)](https://semver.org/spec/v2.0.0.html)

`rsql_driver_polars` contains utilities for implementing Polars-based drivers.

## Components

- `Connection`: Implements `rsql_driver::Connection` over a Polars `SQLContext`, executing SQL
  statements with `?` placeholder substitution, converting Polars `DataFrame` rows into rsql
  values, and exposing registered table schemas through `metadata()`.
- `get_table_name`: Derives a SQL table name from a file path by extracting the file name stem
  before the first `.` (for example, `/path/to/users.csv` becomes `users`).
