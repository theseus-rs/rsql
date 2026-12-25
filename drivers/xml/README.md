# `rsql_driver_xml`

[![Documentation](https://docs.rs/rsql_driver_xml/badge.svg)](https://docs.rs/rsql_driver_xml)
[![Code Coverage](https://codecov.io/gh/theseus-rs/rsql/branch/main/graph/badge.svg)](https://codecov.io/gh/theseus-rs/rsql)
[![Latest version](https://img.shields.io/crates/v/rsql_driver_xml.svg)](https://crates.io/crates/rsql_driver_xml)
[![License](https://img.shields.io/crates/l/rsql_driver_xml)](https://github.com/theseus-rs/rsql#license)
[![Semantic Versioning](https://img.shields.io/badge/%E2%9A%99%EF%B8%8F_SemVer-2.0.0-blue)](https://semver.org/spec/v2.0.0.html)

`rsql_driver_xml` is a data driver for XML files.

## Usage

Driver URL format:

```text
xml://<file>[?<options>]
```

```shell
rsql --url 'xml://users.xml' -- 'SELECT * FROM users;'
```

The driver converts XML documents to JSON and loads them using
[Polars SQL](https://docs.pola.rs/user-guide/sql). The file is registered as a SQL table named
after the file name stem before the first `.` (for example, `users.xml` is registered as table
`users`).

During XML-to-JSON conversion, XML attributes are stored with an `@` prefix (for example, `@attr`),
text content in elements with attributes or mixed child elements is stored under `#text`, and
repeated sibling elements are collected into arrays.

### Driver Configuration

| Parameter             | Description                                                                                                   | Default |
|-----------------------|---------------------------------------------------------------------------------------------------------------|---------|
| `infer_schema_length` | Number of rows to use when inferring the schema (`0` scans the entire file).                                  | `100`   |
| `ignore_errors`       | Whether to ignore errors. If `true`, errors will be ignored. If `false`, errors will cause the query to fail. | `false` |
