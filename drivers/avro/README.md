# `rsql_driver_avro`

[![Documentation](https://docs.rs/rsql_driver_avro/badge.svg)](https://docs.rs/rsql_driver_avro)
[![Code Coverage](https://codecov.io/gh/theseus-rs/rsql/branch/main/graph/badge.svg)](https://codecov.io/gh/theseus-rs/rsql)
[![Latest version](https://img.shields.io/crates/v/rsql_driver_avro.svg)](https://crates.io/crates/rsql_driver_avro)
[![License](https://img.shields.io/crates/l/rsql_driver_avro)](https://github.com/theseus-rs/rsql#license)
[![Semantic Versioning](https://img.shields.io/badge/%E2%9A%99%EF%B8%8F_SemVer-2.0.0-blue)](https://semver.org/spec/v2.0.0.html)

`rsql_driver_avro` is a data driver for [Apache Avro](https://avro.apache.org/) files.

## Usage

Driver URL format:

```text
avro://<file>
```

```shell
rsql --url 'avro://users.avro' -- 'SELECT * FROM users;'
```

The driver is implemented using [Polars SQL](https://docs.pola.rs/user-guide/sql). The file is
registered as a SQL table named after the file name stem before the first `.` (for example,
`users.avro` is registered as table `users`).
