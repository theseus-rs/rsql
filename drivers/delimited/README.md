# `rsql_driver_delimited`

[![Documentation](https://docs.rs/rsql_driver_delimited/badge.svg)](https://docs.rs/rsql_driver_delimited)
[![Code Coverage](https://codecov.io/gh/theseus-rs/rsql/branch/main/graph/badge.svg)](https://codecov.io/gh/theseus-rs/rsql)
[![Latest version](https://img.shields.io/crates/v/rsql_driver_delimited.svg)](https://crates.io/crates/rsql_driver_delimited)
[![License](https://img.shields.io/crates/l/rsql_driver_delimited)](https://github.com/theseus-rs/rsql#license)
[![Semantic Versioning](https://img.shields.io/badge/%E2%9A%99%EF%B8%8F_SemVer-2.0.0-blue)](https://semver.org/spec/v2.0.0.html)

`rsql_driver_delimited` is a data driver for character-delimited files.

## Usage

Driver URL format:

```text
delimited://<file>[?<options>]
```

```shell
rsql --url 'delimited://users.txt?separator=|&has_header=true' -- 'SELECT * FROM users;'
```

The driver is implemented using [Polars SQL](https://docs.pola.rs/user-guide/sql). The file is
registered as a SQL table named after the file name stem before the first `.` (for example,
`users.txt` is registered as table `users`).

The `separator`, `quote`, and `eol` options each require a single ASCII character (percent-encode
URL-reserved characters as needed). Setting `infer_schema_length=0` scans the entire file when
inferring column types.

### Driver Configuration

| Parameter                | Description                                                                                                   | Default |
|--------------------------|---------------------------------------------------------------------------------------------------------------|---------|
| `has_header`             | Whether the file has a header row.                                                                            | `true`  |
| `separator`              | Single ASCII character used to separate fields in the file.                                                   | `,`     |
| `quote`                  | Single ASCII character used to quote fields in the file. When omitted, quoting is disabled.                   | `None`  |
| `eol`                    | Single ASCII character used to separate lines in the file.                                                    | `\n`    |
| `skip_rows`              | Number of rows to skip before reading the data.                                                               | `0`     |
| `skip_rows_after_header` | Number of rows to skip after the header.                                                                      | `0`     |
| `truncate_ragged_lines`  | Whether to truncate lines that are longer than the schema.                                                    | `false` |
| `infer_schema_length`    | Number of rows to use when inferring the schema (`0` scans the entire file).                                  | `100`   |
| `ignore_errors`          | Whether to ignore errors. If `true`, errors will be ignored. If `false`, errors will cause the query to fail. | `false` |
