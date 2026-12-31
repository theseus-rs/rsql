# Databricks

The `databricks` driver connects to Databricks SQL warehouses using the Statement Execution REST
API v2.0 and Unity Catalog REST API v2.1.

## URL format

```text
databricks://[:<token>@]<host>[:<port>][/<catalog>[/<schema>]]?warehouse_id=<id>[&<options>]
```

## Options

| Option         | Behavior / default                                                                              |
|----------------|-------------------------------------------------------------------------------------------------|
| `warehouse_id` | Target SQL warehouse ID (or supply `http_path`).                                                |
| `http_path`    | SQL warehouse HTTP path (for example `/sql/1.0/warehouses/<id>`); extracts `warehouse_id`.      |
| `token`        | Personal access token or OAuth bearer token. Also accepted as URL password or `DATABRICKS_TOKEN`. |
| `scheme`       | `https` (default, port `443`) or `http` (port `80` for local emulators).                        |
| `wait_timeout` | Synchronous wait timeout in seconds (`0` to `50`); defaults to `30`.                            |

## Examples

```shell
rsql --url 'databricks://:dapi_token@workspace.cloud.databricks.com/main/default?warehouse_id=abcd1234' -- 'SELECT 1;'
rsql --url 'databricks://workspace.cloud.databricks.com/main/default?http_path=/sql/1.0/warehouses/abcd1234&token=dapi_token' -- 'SHOW TABLES;'
```

## Usage notes

Positional `?` parameters are translated to named Databricks Statement Execution API markers
(`:p1`, `:p2`, ...) outside string literals and comments. Long-running statements poll until
completion, and multi-chunk inline results stream lazily on demand.

Metadata inspection queries the Unity Catalog REST endpoints (`/api/2.1/unity-catalog/catalogs`,
`/schemas`, and `/tables`) to expose catalogs, schemas, tables, views, and columns. This driver is
available on native targets.
