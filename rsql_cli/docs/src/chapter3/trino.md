# Trino

The `trino` driver connects to Trino servers through the Trino HTTP client protocol
(`/v1/statement`).

## URL format

```text
trino://[<user>[:<password>]@]<host>[:<port>][/<catalog>[/<schema>]][?<options>]
```

## Options

| Option         | Behavior / default                                                                            |
|----------------|-----------------------------------------------------------------------------------------------|
| `scheme`       | `https` (default, port `443`) or `http` (port `8080`).                                        |
| `source`       | Client identifier sent in `X-Trino-Source`; defaults to `rsql`.                               |
| `time_zone`    | Session time zone sent in `X-Trino-Time-Zone` (for example `UTC` or `America/New_York`).      |
| `access_token` | Bearer token sent in the `Authorization` header. Cannot be combined with a URL password.      |

## Examples

```shell
rsql --url 'trino://admin@localhost:8080/memory/default?scheme=http' -- 'SELECT 1;'
rsql --url 'trino://user:password@trino.example.com/hive/analytics' -- 'SHOW TABLES;'
rsql --url 'trino://user@trino.example.com/iceberg/prod?access_token=<token>&time_zone=UTC'
```

## Usage notes

When `<user>` is omitted, `rsql` is sent as `X-Trino-User`. Supply a password for HTTP Basic
authentication or `access_token` for Bearer token authentication. Catalog and schema updates from
`USE` statements and session properties from `SET SESSION` / `RESET SESSION` are tracked across
statements on the same connection.

Metadata inspection lists catalogs via `SHOW CATALOGS` and populates schemas, tables, views, and
columns from `information_schema` for the currently selected catalog. This driver is available on
native targets.
