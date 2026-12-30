# `rsql_driver_trino`

[![Documentation](https://docs.rs/rsql_driver_trino/badge.svg)](https://docs.rs/rsql_driver_trino)
[![Code Coverage](https://codecov.io/gh/theseus-rs/rsql/branch/main/graph/badge.svg)](https://codecov.io/gh/theseus-rs/rsql)
[![Latest version](https://img.shields.io/crates/v/rsql_driver_trino.svg)](https://crates.io/crates/rsql_driver_trino)
[![License](https://img.shields.io/crates/l/rsql_driver_trino)](https://github.com/theseus-rs/rsql#license)
[![Semantic Versioning](https://img.shields.io/badge/%E2%9A%99%EF%B8%8F_SemVer-2.0.0-blue)](https://semver.org/spec/v2.0.0.html)

`rsql_driver_trino` connects to Trino servers through the Trino HTTP client protocol
(`/v1/statement`). It is a native-only driver and is enabled by rsql's `driver-trino` feature.

## Connection URL

```text
trino://[<user>[:<password>]@]<host>[:<port>][/<catalog>[/<schema>]][?scheme=<http|https>][&source=<source>][&time_zone=<tz>][&access_token=<token>]
```

HTTPS on port `443` is the default (`scheme=http` defaults to port `8080`). When `<user>` is
omitted, `rsql` is sent as `X-Trino-User`. Supply a password for HTTP Basic authentication or
`access_token` for Bearer token authentication.

## Examples

```shell
rsql --url "trino://admin@localhost:8080/memory/default?scheme=http" -- "SELECT 1;"
rsql --url "trino://user:password@trino.example.com/hive/analytics" -- "SHOW TABLES;"
rsql --url "trino://user@trino.example.com/iceberg/prod?access_token=<jwt>&time_zone=UTC"
```
