# First Query

The easiest way to try `rsql` is to run it with no arguments. When `--url` (`-u`) and
`DATABASE_URL` are omitted, `rsql` opens an interactive session against an in-memory SQLite database
(`rusqlite://`):

```shell
rsql
```

At the prompt, run SQL statements or built-in dot-commands:

```sql
CREATE TABLE greetings (id INTEGER PRIMARY KEY, message TEXT);
INSERT INTO greetings VALUES (1, 'Hello, rsql!');
SELECT * FROM greetings;
.tables
.quit
```

You can also connect via `-u`/`--url` or the `DATABASE_URL` environment variable, execute a script
with `-f`/`--file` (or `-f -` for stdin), or pass one or more statements after `--`:

```shell
# Using -u / --url and inline commands
rsql -u "rusqlite://" -- "SELECT sqlite_version();"

# Using DATABASE_URL
DATABASE_URL="duckdb://" rsql -- "SELECT version();"

# Running a script file
rsql -u "duckdb://" -f script.sql
```

The examples below show how to run a simple query against each supported database family and file
format. Replace placeholders (such as `<user>`, `<host>`, and `<database>`) with your actual
connection details.

## Amazon Athena

```shell
# AWS Athena using the AWS SDK credential chain
rsql --url "athena:///my_database?region=us-east-1&output_location=s3://my-bucket/athena-results/" -- "SELECT 1;"
# Local Moto emulator
rsql --url "athena://test:test@127.0.0.1:5000/default?region=us-east-1&scheme=http&output_location=s3://test-bucket/results/" -- "SELECT 1;"
```

## BigQuery

```shell
# Google Cloud BigQuery with service account key file
rsql --url "bigquery:///my-project/my_dataset?credentials_file=/path/to/service-account.json" -- "SELECT 1;"
# Local BigQuery emulator
rsql --url "bigquery://127.0.0.1:9050/test-project/test_dataset?scheme=http" -- "SELECT 1;"
```

## Cassandra

```shell
rsql --url "cassandra://<user>:<password>@<host>:9042/<keyspace>" -- "SELECT release_version FROM system.local;"
```

## ClickHouse

```shell
rsql --url "clickhouse://default@localhost:8123/default?scheme=http" -- "SELECT version();"
```

See the [ClickHouse guide](../chapter3/clickhouse.md) for authentication and TLS notes.

## CockroachDB

```shell
rsql --url "cockroachdb://<user>[:<password>]@<host>[:<port>]/<database>" -- "SELECT version();"
```

## CrateDB

```shell
rsql --url "cratedb://<user>[:<password>]@<host>[:<port>]/<database>" -- "SELECT version();"
```

## Databricks

```shell
rsql --url "databricks://:dapi_token@<host>/main/default?warehouse_id=<warehouse_id>" -- "SELECT 1;"
```

## DuckDB (in-memory or file)

```shell
# In-memory
rsql --url "duckdb://" -- "SELECT version();"
# File-based
rsql --url "duckdb:///path/to/file.duckdb" -- "SELECT COUNT(*) FROM my_table;"
```

## DynamoDB

```shell
# AWS DynamoDB (uses the AWS SDK credential chain)
rsql --url "dynamodb://dynamodb.us-east-1.amazonaws.com?region=us-east-1" -- 'SELECT * FROM "my_table";'
# DynamoDB Local
rsql --url "dynamodb://test:test@localhost:8000?scheme=http&region=us-east-1" -- ".tables"
```

## FlightSQL

```shell
rsql --url "flightsql://localhost:31337?scheme=http" -- "SELECT 1;"
```

See the [FlightSQL guide](../chapter3/flightsql.md) for authentication and TLS notes.

## H2 (in-memory or file)

```shell
rsql --url "h2://" -- "SELECT H2VERSION();"
rsql --url "h2:./example" -- "SELECT 42;"
```

The H2 driver downloads and caches H2 2.5.252 and its runtime dependencies from Maven Central.
`h2://` creates a private in-memory database; a file URL retains data between sessions. See the
[H2 guide](../chapter3/h2.md) for options.

## JDBC

Resolve a JDBC driver and its runtime dependencies from Maven Central:

```shell
rsql --url "jdbc:postgresql://localhost/example?user=postgres&dependency=org.postgresql:postgresql:42.7.13&driver=org.postgresql.Driver" -- "SELECT version();"
```

Omit `driver` to use JDBC service discovery. See [JDBC](../chapter3/jdbc.md) and
[H2](../chapter3/h2.md) for URL options, Java runtime setup, and offline caching.

## MariaDB

```shell
rsql --url "mariadb://<user>[:<password>]@<host>[:<port>]/<database>" -- "SELECT version();"
```

## MySQL

```shell
rsql --url "mysql://<user>[:<password>]@<host>[:<port>]/<database>" -- "SELECT version();"
```

## PostgreSQL (`postgres` vs `postgresql`)

`rsql` includes two PostgreSQL drivers:

- `postgres://` uses the native `tokio-postgres` (`rust-postgres`) client (unencrypted connections
  only; no TLS).
- `postgresql://` uses `SQLx` and supports TLS (`sslmode`, `sslrootcert`, `sslcert`/`sslkey`).

Both drivers support starting a managed local PostgreSQL instance with `?embedded=true`:

```shell
# Native rust-postgres driver
rsql --url "postgres://?embedded=true" -- "SELECT version();"
rsql --url "postgres://<user>:<password>@<host>:<port>/<database>" -- "SELECT COUNT(*) FROM my_table;"

# SQLx driver (recommended when TLS is required)
rsql --url "postgresql://?embedded=true" -- "SELECT version();"
rsql --url "postgresql://<user>:<password>@<host>:<port>/<database>" -- "SELECT COUNT(*) FROM my_table;"
```

## Amazon Redshift

```shell
rsql --url "redshift://<user>[:<password>]@<host>[:<port>]/<database>" -- "SELECT version();"
```

## ScyllaDB

```shell
rsql --url "scylladb://<user>:<password>@<host>:9042/<keyspace>" -- "SELECT release_version FROM system.local;"
```

## Snowflake

```shell
# Key-pair authentication (private_key_file and public_key_file are required)
rsql --url "snowflake://<user>@<account>.snowflakecomputing.com/?private_key_file=<pkey_file>&public_key_file=<pubkey_file>" -- "SELECT CURRENT_VERSION();"
# OAuth bearer token authentication
rsql --url "snowflake://<user>:<token>@<account>.snowflakecomputing.com/" -- "SELECT CURRENT_VERSION();"
```

## SQL Server

```shell
rsql --url "sqlserver://<user>:<password>@<host>[:<port>]/<database>" -- "SELECT @@VERSION;"
```

## SQLite (`rusqlite` vs `sqlite`)

`rsql` includes two SQLite drivers:

- `rusqlite://` uses `rusqlite` directly and is the default URL when `--url` is omitted.
- `sqlite://` uses `SQLx`, supports SQLite URI query parameters (`mode`, `cache`, `immutable`,
  `vfs`), and is selected by `file://` auto-detection for SQLite files.

### SQLite (Rusqlite)

```shell
rsql --url "rusqlite://" -- "SELECT sqlite_version();"
rsql --url "rusqlite://example.sqlite" -- "SELECT name FROM sqlite_master WHERE type = 'table';"
```

### SQLite (SQLx)

```shell
rsql --url "sqlite://" -- "SELECT sqlite_version();"
rsql --url "sqlite://example.sqlite?mode=ro" -- "SELECT name FROM sqlite_master WHERE type = 'table';"
```

## Trino

```shell
rsql --url "trino://admin@localhost:8080/memory/default?scheme=http" -- "SELECT 1;"
```

## Querying Data Files (CSV, Parquet, etc.)

```shell
rsql --url "csv:///path/to/data.csv" -- "SELECT * FROM data LIMIT 5;"
rsql --url "parquet:///path/to/data.parquet" -- "SELECT column1, column2 FROM data WHERE column3 > 100;"
```

See the [Drivers chapter](../chapter3/index.md) for all 42 drivers, including Excel, JSON, Avro,
ORC, S3, HTTP/HTTPS, and compressed files.

## Tips

- Use `--format` or `.format` to switch output formats (see
  [Output Formats & Themes](./formats-and-themes.md)).
- Use `.help` inside the REPL to list available commands, or browse
  [CLI Options & Environment Variables](./cli-options.md) and
  [Interactive REPL & Scripting](./repl-and-scripting.md).
- For more tips and troubleshooting, see the [FAQ & Tips](../appendix/index.md#tips--tricks).
