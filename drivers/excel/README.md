# `rsql_driver_excel`

[![Documentation](https://docs.rs/rsql_driver_excel/badge.svg)](https://docs.rs/rsql_driver_excel)
[![Code Coverage](https://codecov.io/gh/theseus-rs/rsql/branch/main/graph/badge.svg)](https://codecov.io/gh/theseus-rs/rsql)
[![Latest version](https://img.shields.io/crates/v/rsql_driver_excel.svg)](https://crates.io/crates/rsql_driver_excel)
[![License](https://img.shields.io/crates/l/rsql_driver_excel)](https://github.com/theseus-rs/rsql#license)
[![Semantic Versioning](https://img.shields.io/badge/%E2%9A%99%EF%B8%8F_SemVer-2.0.0-blue)](https://semver.org/spec/v2.0.0.html)

`rsql_driver_excel` is a data driver for Excel spreadsheet files.

## Usage

Driver URL format:

```text
excel://<file>[?<options>]
```

```shell
rsql --url 'excel://workbook.xlsx?has_header=true' -- 'SELECT * FROM workbook;'
```

The driver reads workbooks using `calamine` and queries them with
[Polars SQL](https://docs.pola.rs/user-guide/sql).

- Single-sheet workbooks are registered as one SQL table named after the file name stem before the
  first `.` (for example, `workbook.xlsx` becomes table `workbook`).
- Multi-sheet workbooks register one SQL table per sheet named `<stem>__<sanitized_sheet>`, where
  non-alphanumeric characters in the sheet name are replaced with `_`.
- When `has_header=false`, columns are assigned spreadsheet-style names (`A`, `B`, ..., `Z`, `AA`,
  ...).
- Automatic file-type detection via `file://` recognizes `.xlsx` files only; use the `excel://`
  scheme directly for other Excel workbook formats supported by `calamine` (such as `.xls`,
  `.xlsb`, or `.xlsm`).

### Driver Configuration

| Parameter                | Description                                                                                                   | Default |
|--------------------------|---------------------------------------------------------------------------------------------------------------|---------|
| `has_header`             | Whether each worksheet has a header row.                                                                      | `true`  |
| `skip_rows`              | Number of rows to skip before reading the worksheet.                                                          | `0`     |
| `skip_rows_after_header` | Number of rows to skip after the header row.                                                                  | `0`     |
| `infer_schema_length`    | Number of rows to use when inferring the schema (`0` scans all rows).                                         | `100`   |
| `ignore_errors`          | Whether to ignore errors. If `true`, errors will be ignored. If `false`, errors will cause the query to fail. | `false` |
