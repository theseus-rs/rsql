# `rsql_driver_databricks`

[![Documentation](https://docs.rs/rsql_driver_databricks/badge.svg)](https://docs.rs/rsql_driver_databricks)
[![Code Coverage](https://codecov.io/gh/theseus-rs/rsql/branch/main/graph/badge.svg)](https://codecov.io/gh/theseus-rs/rsql)
[![Latest version](https://img.shields.io/crates/v/rsql_driver_databricks.svg)](https://crates.io/crates/rsql_driver_databricks)
[![License](https://img.shields.io/crates/l/rsql_driver_databricks)](https://github.com/theseus-rs/rsql#license)
[![Semantic Versioning](https://img.shields.io/badge/%E2%9A%99%EF%B8%8F_SemVer-2.0.0-blue)](https://semver.org/spec/v2.0.0.html)

`rsql_driver_databricks` connects to Databricks SQL warehouses through the Databricks SQL Statement
Execution REST API v2.0 and Unity Catalog REST API v2.1. It is a native-only driver and is enabled
by rsql's `driver-databricks` feature.

## Connection URL

```text
databricks://[:<token>@]<host>[:<port>][/<catalog>[/<schema>]]?warehouse_id=<id>[&token=<token>][&http_path=<path>][&scheme=<http|https>][&wait_timeout=<secs>]
```

HTTPS on port `443` is the default (`scheme=http` defaults to port `80`). Supply `warehouse_id`
directly or via `http_path=/sql/1.0/warehouses/<id>`. Authenticate using the URL password, the
`token` query option, or the `DATABRICKS_TOKEN` environment variable.

## Examples

```shell
rsql --url "databricks://:dapi_token@adb-123456.azuredatabricks.net/main/default?warehouse_id=abcd1234" -- "SELECT 1;"
rsql --url "databricks://dbc-example.cloud.databricks.com/main/default?http_path=/sql/1.0/warehouses/abcd1234&token=dapi_token"
```
