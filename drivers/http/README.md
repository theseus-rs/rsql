# `rsql_driver_http`

[![Documentation](https://docs.rs/rsql_driver_http/badge.svg)](https://docs.rs/rsql_driver_http)
[![Code Coverage](https://codecov.io/gh/theseus-rs/rsql/branch/main/graph/badge.svg)](https://codecov.io/gh/theseus-rs/rsql)
[![Latest version](https://img.shields.io/crates/v/rsql_driver_http.svg)](https://crates.io/crates/rsql_driver_http)
[![License](https://img.shields.io/crates/l/rsql_driver_http)](https://github.com/theseus-rs/rsql#license)
[![Semantic Versioning](https://img.shields.io/badge/%E2%9A%99%EF%B8%8F_SemVer-2.0.0-blue)](https://semver.org/spec/v2.0.0.html)

`rsql_driver_http` is a data HTTP driver that downloads a remote resource and delegates to the
matching rsql driver. It shares the implementation provided by
[`rsql_driver_https`](https://docs.rs/rsql_driver_https).

## Usage

Driver URL format:

```text
http://<host>[:<port>][/<path>][?<options>]
```

```shell
rsql --url 'http://example.com/users.csv?_headers=Accept=text/csv;X-Custom=value' -- 'SELECT * FROM users;'
```

- `_headers`: Optional query parameter containing semicolon-separated `key=value` HTTP request
  headers (for example, `_headers=Accept=text/csv;Authorization=Bearer token`).
- Query and header forwarding: Other URL query parameters are sent both as HTTP query parameters
  and as HTTP request headers, and all URL query parameters are also forwarded to the delegated
  inner driver.
- Default `User-Agent`: When no `User-Agent` header is supplied (case-insensitive), the driver
  sends `rsql_driver_https/<version> (<os>; <arch>)`.
- File-type detection and delegation: The response body is saved to a temporary directory. File
  type is detected from the response `Content-Type` header (ignoring generic `text/plain` and
  `application/octet-stream`), falling back to the file extension and magic bytes via `file_type`.
  The driver then delegates via `DriverManager::get_by_file_type`, which requires the inner format
  driver (for example, `rsql_driver_csv`) to be registered with `DriverManager`.
- Header tables: After connecting to the delegated driver, the driver creates `request_headers` and
  `response_headers` SQL tables (each with `header` and `value` columns) so HTTP headers can be
  queried alongside the downloaded data.
