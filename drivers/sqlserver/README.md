# `rsql_driver_sqlserver`

[![Documentation](https://docs.rs/rsql_driver_sqlserver/badge.svg)](https://docs.rs/rsql_driver_sqlserver)
[![Code Coverage](https://codecov.io/gh/theseus-rs/rsql/branch/main/graph/badge.svg)](https://codecov.io/gh/theseus-rs/rsql)
[![Latest version](https://img.shields.io/crates/v/rsql_driver_sqlserver.svg)](https://crates.io/crates/rsql_driver_sqlserver)
[![License](https://img.shields.io/crates/l/rsql_driver_sqlserver)](https://github.com/theseus-rs/rsql#license)
[![Semantic Versioning](https://img.shields.io/badge/%E2%9A%99%EF%B8%8F_SemVer-2.0.0-blue)](https://semver.org/spec/v2.0.0.html)

`rsql_driver_sqlserver` connects rsql to Microsoft SQL Server using Tiberius.

## Usage

Driver URL format:

```text
sqlserver://[<user>[:<password>]@]<host>[:<port>][/<database>][?<options>]
```

```shell
rsql --url 'sqlserver://user:password@db.example.com:1433/example?encrypt=true&ApplicationName=rsql' -- 'SELECT @@VERSION;'
```

The default host is `localhost` and the default port is `1433`. Query parameters are
case-insensitive:

- Connection overrides: `server` (accepts `tcp:<host>,<port>`, `<host>,<port>`, or `<host>`),
  `database`, `uid` / `username` / `user` / `user id`, and `password` / `pwd` override the
  corresponding URL components.
- `encrypt`: Defaults to `Required` (equivalent to `true`). Accepted values are `true` / `yes`
  (`Required`), `false` / `no` (`Off`), and `DANGER_PLAINTEXT` (`NotSupported`).
- `encryption`: Legacy option used when `encrypt` is omitted; accepts `off`, `on`, `not_supported`,
  or `required`.
- `TrustServerCertificate`: Accepts `true` / `false` / `yes` / `no` (defaults to `false`) to skip
  server certificate verification. Mutually exclusive with `TrustServerCertificateCA`.
- `TrustServerCertificateCA`: Path to a custom CA certificate file. Mutually exclusive with
  `TrustServerCertificate`.
- `ApplicationName` (alias `Application Name`): Sets the client application name.
- `IntegratedSecurity`: Accepts `true` / `false` / `yes` / `no` for Windows integrated
  authentication (Windows builds only).

Note: macOS builds currently have no TLS backend enabled in `tiberius` (Linux and Windows builds
enable `vendored-openssl`), so plaintext settings such as `encrypt=DANGER_PLAINTEXT` may be needed
on macOS.
