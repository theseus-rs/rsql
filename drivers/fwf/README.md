# `rsql_driver_fwf`

[![Documentation](https://docs.rs/rsql_driver_fwf/badge.svg)](https://docs.rs/rsql_driver_fwf)
[![Code Coverage](https://codecov.io/gh/theseus-rs/rsql/branch/main/graph/badge.svg)](https://codecov.io/gh/theseus-rs/rsql)
[![Latest version](https://img.shields.io/crates/v/rsql_driver_fwf.svg)](https://crates.io/crates/rsql_driver_fwf)
[![License](https://img.shields.io/crates/l/rsql_driver_fwf)](https://github.com/theseus-rs/rsql#license)
[![Semantic Versioning](https://img.shields.io/badge/%E2%9A%99%EF%B8%8F_SemVer-2.0.0-blue)](https://semver.org/spec/v2.0.0.html)

`rsql_driver_fwf` is a data driver for fixed-width format (FWF) files.

## Usage

Driver URL format:

```text
fwf://<file>?widths=<widths>[&headers=<headers>]
```

```shell
rsql --url 'fwf://users.fwf?widths=5,20,10&headers=id,name,city' -- 'SELECT * FROM users;'
```

The driver is implemented using [Polars SQL](https://docs.pola.rs/user-guide/sql). The file is
registered as a SQL table named after the file name stem before the first `.` (for example,
`users.fwf` is registered as table `users`).

Each line is sliced by the configured byte widths, trimmed of leading and trailing whitespace, and
loaded as string columns. Lines shorter than the total configured byte width (or sliced outside a
UTF-8 character boundary) return an error.

### Driver Configuration

| Parameter | Description                                                                                             | Default       |
|-----------|---------------------------------------------------------------------------------------------------------|---------------|
| `widths`  | Required comma-separated positive byte widths for each column (parsed as `u16`, for example `5,20,10`). | Required      |
| `headers` | Optional comma-separated column names. Must match the number of columns in `widths`.                    | `A`, `B`, ... |
