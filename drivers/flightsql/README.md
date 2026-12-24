# `rsql_driver_flightsql`

[![Documentation](https://docs.rs/rsql_driver_flightsql/badge.svg)](https://docs.rs/rsql_driver_flightsql)
[![Code Coverage](https://codecov.io/gh/theseus-rs/rsql/branch/main/graph/badge.svg)](https://codecov.io/gh/theseus-rs/rsql)
[![Latest version](https://img.shields.io/crates/v/rsql_driver_flightsql.svg)](https://crates.io/crates/rsql_driver_flightsql)
[![License](https://img.shields.io/crates/l/rsql_driver_flightsql)](https://github.com/theseus-rs/rsql#license)
[![Semantic Versioning](https://img.shields.io/badge/%E2%9A%99%EF%B8%8F_SemVer-2.0.0-blue)](https://semver.org/spec/v2.0.0.html)

`rsql_driver_flightsql` connects rsql to
[Apache Arrow FlightSQL](https://arrow.apache.org/docs/format/FlightSql.html) servers.

## Usage

Driver URL format:

```text
flightsql://[<user>[:<password>]@]<host>[:<port>][?scheme=<http|https>]
```

```shell
rsql --url 'flightsql://user:password@localhost:31337?scheme=http' -- 'SELECT 1;'
```

The default port is `31337` and `scheme` defaults to `https`. When a username is supplied, the
driver performs a FlightSQL basic-authentication handshake before executing queries.

TLS is not currently enabled in this crate's `tonic` dependency; use `scheme=http` unless TLS
support is enabled for `tonic`.
