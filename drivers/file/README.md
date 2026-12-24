# `rsql_driver_file`

[![Documentation](https://docs.rs/rsql_driver_file/badge.svg)](https://docs.rs/rsql_driver_file)
[![Code Coverage](https://codecov.io/gh/theseus-rs/rsql/branch/main/graph/badge.svg)](https://codecov.io/gh/theseus-rs/rsql)
[![Latest version](https://img.shields.io/crates/v/rsql_driver_file.svg)](https://crates.io/crates/rsql_driver_file)
[![License](https://img.shields.io/crates/l/rsql_driver_file)](https://github.com/theseus-rs/rsql#license)
[![Semantic Versioning](https://img.shields.io/badge/%E2%9A%99%EF%B8%8F_SemVer-2.0.0-blue)](https://semver.org/spec/v2.0.0.html)

`rsql_driver_file` is a local file driver that detects a file's type and delegates to the matching
rsql driver.

## Usage

Driver URL format:

```text
file://<file>[?<options>]
```

```shell
rsql --url 'file://users.csv?has_header=true' -- 'SELECT * FROM users;'
```

The driver inspects the file using `file_type` (via file extension and content magic bytes) and
delegates to the matching driver returned by `DriverManager::get_by_file_type`. The target format
driver (for example, `rsql_driver_csv`, `rsql_driver_parquet`, or `rsql_driver_sqlite`) must be
registered with `DriverManager`. Any query parameters in the URL are forwarded unchanged to the
delegated driver.
