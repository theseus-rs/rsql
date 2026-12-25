# `rsql_driver_orc`

[![Documentation](https://docs.rs/rsql_driver_orc/badge.svg)](https://docs.rs/rsql_driver_orc)
[![Code Coverage](https://codecov.io/gh/theseus-rs/rsql/branch/main/graph/badge.svg)](https://codecov.io/gh/theseus-rs/rsql)
[![Latest version](https://img.shields.io/crates/v/rsql_driver_orc.svg)](https://crates.io/crates/rsql_driver_orc)
[![License](https://img.shields.io/crates/l/rsql_driver_orc)](https://github.com/theseus-rs/rsql#license)
[![Semantic Versioning](https://img.shields.io/badge/%E2%9A%99%EF%B8%8F_SemVer-2.0.0-blue)](https://semver.org/spec/v2.0.0.html)

`rsql_driver_orc` is a data driver for [Apache ORC](https://orc.apache.org/) (Optimized Row
Columnar) files.

## Usage

Driver URL format:

```text
orc://<file>
```

```shell
rsql --url 'orc://users.orc' -- 'SELECT * FROM users;'
```

The driver is implemented using [Polars SQL](https://docs.pola.rs/user-guide/sql). The file is
registered as a SQL table named after the file name stem before the first `.` (for example,
`users.orc` is registered as table `users`).

Supported primitive column types are `bool`, signed integers (`i8`, `i16`, `i32`, `i64`), unsigned
integers (`u8`, `u16`, `u32`, `u64`, with `u8` and `u16` widened to `u32`), floating-point numbers
(`f32`, `f64`), and UTF-8 strings. Columns with other types return an unsupported data type error.
