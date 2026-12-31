# `rsql_driver_bigquery`

[![Documentation](https://docs.rs/rsql_driver_bigquery/badge.svg)](https://docs.rs/rsql_driver_bigquery)
[![Code Coverage](https://codecov.io/gh/theseus-rs/rsql/branch/main/graph/badge.svg)](https://codecov.io/gh/theseus-rs/rsql)
[![Latest version](https://img.shields.io/crates/v/rsql_driver_bigquery.svg)](https://crates.io/crates/rsql_driver_bigquery)
[![License](https://img.shields.io/crates/l/rsql_driver_bigquery)](https://github.com/theseus-rs/rsql#license)
[![Semantic Versioning](https://img.shields.io/badge/%E2%9A%99%EF%B8%8F_SemVer-2.0.0-blue)](https://semver.org/spec/v2.0.0.html)

`rsql_driver_bigquery` connects to Google BigQuery through the BigQuery REST API v2. It is a
native-only driver and is enabled by rsql's `driver-bigquery` feature.

## Connection URL

```text
bigquery://[<host>[:<port>]]/<project>[/<dataset>][?credentials_file=<path>][&access_token=<token>][&location=<location>][&scheme=<http|https>][&timeout_ms=<ms>]
```

When `<host>` is omitted (`bigquery:///<project>[/<dataset>]`), connections default to
`https://bigquery.googleapis.com:443`. Supply `credentials_file` for a Google service account JSON
key file (or set `GOOGLE_APPLICATION_CREDENTIALS`), or pass `access_token` for OAuth2 bearer token
authentication. For local emulators, specify the host, port, and `scheme=http`.

## Examples

```shell
# Google Cloud BigQuery with service account key file
rsql --url "bigquery:///my-project/my_dataset?credentials_file=/path/to/service-account.json" -- "SELECT 1;"

# Google Cloud BigQuery with OAuth2 access token
rsql --url "bigquery:///my-project/my_dataset?access_token=<token>&location=US" -- "SELECT 1;"

# Local BigQuery emulator
rsql --url "bigquery://127.0.0.1:9050/test-project/test_dataset?scheme=http" -- "SELECT 1;"
```
