<p align="center"><img width="250" height="250" src="rsql_cli/resources/rsql.png"></p>

# rsql

[![ci](https://github.com/theseus-rs/rsql/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/theseus-rs/rsql/actions/workflows/ci.yml)
[![Documentation](https://docs.rs/rsql_core/badge.svg)](https://docs.rs/rsql_core)
[![Code Coverage](https://codecov.io/gh/theseus-rs/rsql/branch/main/graph/badge.svg)](https://codecov.io/gh/theseus-rs/rsql)
[![Latest version](https://img.shields.io/crates/v/rsql_cli.svg)](https://crates.io/crates/rsql_cli)
[![Github All Releases](https://img.shields.io/github/downloads/theseus-rs/rsql/total.svg)](https://theseus-rs.github.io/rsql/rsql_cli/)
[![License](https://img.shields.io/crates/l/rsql_cli)](https://github.com/theseus-rs/rsql#license)
[![Semantic Versioning](https://img.shields.io/badge/%E2%9A%99%EF%B8%8F_SemVer-2.0.0-blue)](https://semver.org/spec/v2.0.0.html)

> A modern, feature-rich command line SQL interface for data

`rsql` is a powerful and user-friendly command line SQL client that works with over 40 different
data sources and formats. Whether you're working with databases, files, or cloud services, `rsql`
provides a consistent and intuitive interface for all your data querying needs.

## Highlights

- **Universal SQL Interface**: Query databases, files, and cloud services with standard SQL
- **Rich Interactive Experience**: Syntax highlighting, auto-completion, and command history
- **Multiple Output Formats**: PostgreSQL-style tables, ASCII, Unicode, JSON, CSV, HTML, Markdown, and more
- **Extensive Data Source Support**: PostgreSQL, MySQL, SQLite, DuckDB, H2, JDBC, Parquet, CSV,
  Excel, and many more
- **Compression Support**: Automatically handles compressed files (Gzip, Brotli, Bzip2, LZ4, XZ, Zstd)
- **Embedded Databases**: Run DuckDB, H2, PostgreSQL, or SQLite queries without an external database server
- **Multilingual**: Interface available in 100+ languages

[demo.webm](https://github.com/user-attachments/assets/613fdefb-753a-4bb2-acd2-66539d4f2068)

## Quick Start

### Installation

**Linux / macOS:**

```shell
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/theseus-rs/rsql/releases/latest/download/rsql_cli-installer.sh | sh
```
or [Homebrew](https://brew.sh/):
```shell
brew install rsql
```

**Windows:**

```shell
irm https://github.com/theseus-rs/rsql/releases/latest/download/rsql_cli-installer.ps1 | iex
```

**Cargo:**

```shell
cargo install rsql_cli
```

For detailed installation instructions (including `cargo-binstall`, Windows MSI, and Homebrew tap),
visit the [rsql documentation](https://theseus-rs.github.io/rsql/rsql_cli/).

### Basic Usage

**Interactive Mode:**

```shell
# Start with an in-memory SQLite database (default)
rsql

# Connect to a database
rsql --url "postgresql://user:pass@localhost/mydb"

# Query a CSV file
rsql --url "csv://data.csv"

# Use DuckDB for in-memory analytics
rsql --url "duckdb://"
```

**Execute Single Query:**

```shell
# Run a query and exit
rsql --url "sqlite://database.db" -- "SELECT * FROM users LIMIT 10"

# Query a Parquet file (table name is derived from the filename stem)
rsql --url "parquet://data.parquet" -- "SELECT column1, COUNT(*) FROM data GROUP BY column1"
```

## Supported Data Sources

### Databases

- **Amazon Athena** (`athena://`)
- **Apache Cassandra** (`cassandra://`)
- **ClickHouse** (`clickhouse://`)
- **CockroachDB** (`cockroachdb://`)
- **CrateDB** (`cratedb://`)
- **Databricks** (`databricks://`)
- **DuckDB** (`duckdb://`) - High-performance analytics
- **DynamoDB** (`dynamodb://`)
- **Google BigQuery** (`bigquery://`)
- **H2** (`h2://`)
- **JDBC** (`jdbc:<subprotocol>:<database>`) - JDBC drivers running in [Ristretto](https://github.com/theseus-rs/ristretto)
- **MySQL** / **MariaDB** (`mysql://` / `mariadb://`)
- **PostgreSQL** (`postgresql://` / `postgres://`) - Including embedded PostgreSQL
- **Redshift** (`redshift://`)
- **ScyllaDB** (`scylladb://`) - Including Scylla Cloud TLS and private Client Routes
- **Snowflake** (`snowflake://`)
- **SQL Server** (`sqlserver://`)
- **SQLite** (`sqlite://` / `rusqlite://`)
- **Trino** (`trino://`)

### File Formats

- **Arrow** (`arrow://`) - In-memory columnar format
- **Avro** (`avro://`) - Binary serialization format
- **CSV/TSV** (`csv://` / `tsv://`) - Comma/tab-separated values
- **Delimited** (`delimited://`) - Delimited text with configurable separator
- **Excel** (`excel://`) - `.xlsx`, `.xls`, `.xlsm`, and `.xlsb` spreadsheets
- **File** (`file://`) - Automatic file-type detection
- **Fixed Width** (`fwf://`) - Fixed-width format
- **JSON/JSONL** (`json://` / `jsonl://`) - JSON documents
- **ODS** (`ods://`) - OpenDocument Spreadsheet
- **ORC** (`orc://`) - Optimized row columnar format
- **Parquet** (`parquet://`) - Columnar storage format
- **XML** (`xml://`) - XML documents
- **YAML** (`yaml://`) - YAML documents

### Cloud & Remote

- **FlightSQL** (`flightsql://`) - Apache Arrow Flight SQL
- **HTTP/HTTPS** (`http://` / `https://`) - Remote files
- **S3** (`s3://`) - Amazon S3 and S3-compatible storage

### Compression

Automatically detects and queries inner file formats for: Brotli (`brotli://`), Bzip2 (`bzip2://`),
Gzip (`gzip://`), LZ4 (`lz4://`), XZ (`xz://`), Zstd (`zstd://`)

## Common Use Cases

### Database Operations

```shell
# Connect to PostgreSQL
rsql --url "postgresql://user:pass@localhost/mydb"

# Use embedded PostgreSQL (no external setup required)
rsql --url "postgresql://?embedded=true"

# SQLite file
rsql --url "sqlite://database.db"

# ScyllaDB keyspace
rsql --url "scylladb://localhost:9042/my_keyspace"
```

### JDBC and H2

```shell
# H2 in memory; downloads and caches the driver automatically
rsql --url "h2://" -- "SELECT H2VERSION();"

# H2 database persisted on disk
rsql --url "h2:./example"

# PostgreSQL through a JDBC driver resolved from Maven Central
rsql --url "jdbc:postgresql://localhost/example?user=postgres&dependency=org.postgresql:postgresql:42.7.13&driver=org.postgresql.Driver" -- "SELECT version();"
```

### File Analysis

```shell
# Analyze CSV data (table name is derived from the filename before the first dot)
rsql --url "csv://sales.csv" -- "SELECT region, SUM(revenue) FROM sales GROUP BY region"

# Query Excel spreadsheet (single-sheet workbooks use the filename stem; multi-sheet use <stem>__<sheet>)
rsql --url "excel://report.xlsx" -- "SELECT * FROM report WHERE amount > 1000"

# Analyze Parquet files
rsql --url "parquet://logs.parquet" -- "SELECT date, COUNT(*) FROM logs GROUP BY date"
```

### Data Transformation

```shell
# Convert CSV to JSON (disable footer for clean machine-readable output)
rsql --url "csv://input.csv" --format json --footer false -- "SELECT * FROM input"

# Query compressed files via the compression or file:// driver
rsql --url "gzip://data.csv.gz" -- "SELECT column1, column2 FROM data"

# Combine multiple formats
rsql --url "duckdb://" -- "
  SELECT * FROM read_csv_auto('file1.csv')
  UNION ALL
  SELECT * FROM read_parquet('file2.parquet')
"
```

## Advanced Features

### Output Formats

Control output with `--format`:

- `psql` - PostgreSQL-style table (default)
- `ascii` - ASCII table
- `csv` - Comma-separated values
- `expanded` - Vertical field/value layout for wide tables
- `html` - HTML table
- `json` / `jsonl` - JSON / JSON Lines format
- `markdown` - Markdown table
- `plain` - Borderless table
- `sqlite` - SQLite pipe-separated values
- `tsv` - Tab-separated values
- `unicode` - Unicode box-drawing table
- `xml` - XML format
- `yaml` - YAML format

### Configuration

```shell
# Set output format without footer for piping
rsql --url "sqlite://db.sqlite" --format json --footer false

# Limit rows returned
rsql --url "postgresql://..." --limit 50

# Expanded output for wide tables
rsql --url "..." --format expanded
```

## Examples

### File Format Examples

**CSV with custom options:**

```shell
rsql --url "csv://data.csv?has_header=true&skip_rows=1"
```

**Fixed-width file:**

```shell
rsql --url "fwf://data.txt?widths=10,20,15&headers=id,name,email"
```

**Delimited file with custom separator:**

```shell
rsql --url "delimited://data.txt?separator=|&has_header=true"
```

### Database Examples

**PostgreSQL with SSL:**

```shell
rsql --url "postgresql://user:pass@localhost/db?sslmode=require"
```

**MySQL with charset:**

```shell
rsql --url "mysql://user:pass@localhost/db?charset=utf8mb4"
```

### Library Usage

To use `rsql` drivers programmatically from Rust, see the runnable example in
[`examples/drivers/src/main.rs`](examples/drivers/src/main.rs) and the
[`rsql_drivers`](rsql_drivers/README.md) documentation.

## Features

| Feature               | Description                                                                                                                                                                                                                                                  |
|-----------------------|--------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| Data Sources          | Arrow, Athena, Avro, BigQuery, Cassandra, ClickHouse, CockroachDB, CrateDB, CSV, Databricks, Delimited, DuckDB, DynamoDB, Excel, File, FlightSQL, FWF, H2, HTTP, HTTPS, JDBC, JSON, JSONL, MariaDB, MySQL, ODS, ORC, Parquet, PostgreSQL, Redshift, S3, ScyllaDB, Snowflake, SQLite3, SQL Server, Trino, TSV, XML, YAML |
| Compression           | Brotli, Bzip2, Gzip, LZ4, XZ, Zstd                                                                                                                                                                                                                           |
| Syntax Highlighting   | ✅ Full SQL syntax highlighting                                                                                                                                                                                                                               |
| Result Highlighting   | ✅ Color output for better readability                                                                                                                                                                                                                        |
| Query Auto-completion | ✅ Smart completion for SQL keywords, schemas, tables, aliases, and columns                                                                                                                                                                                   |
| History               | ✅ Command history with search                                                                                                                                                                                                                                |
| SQL File Execution    | ✅ Execute `.sql` files and REPL scripts directly                                                                                                                                                                                                             |
| Embedded Databases    | ✅ DuckDB, H2, PostgreSQL, and SQLite with no external server required                                                                                                                                                                                        |
| Output Formats        | ascii, csv, expanded, html, json, jsonl, markdown, plain, psql, sqlite, tsv, unicode, xml, yaml                                                                                                                                                              |
| Localized Interface   | 100+ languages¹                                                                                                                                                                                                                                              |
| Key Bindings          | emacs, vi                                                                                                                                                                                                                                                    |

¹ Initial translations were machine-generated; human translations are welcome (see [CONTRIBUTING.md](CONTRIBUTING.md)).

## Connection URLs

| Driver             | URL                                                                                                                                                                                                                                                                        |
|--------------------|----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| arrow (polars)     | `arrow://<file>`                                                                                                                                                                                                                                                           |
| athena             | `athena://[<access_key_id>:<secret_access_key>@][<host>[:<port>]][/<database>][?region=<region>][&catalog=<catalog>][&workgroup=<workgroup>][&output_location=<s3://...>][&session_token=<token>][&scheme=<http\|https>]`                                                   |
| avro (polars)      | `avro://<file>`                                                                                                                                                                                                                                                            |
| bigquery           | `bigquery://[<host>[:<port>]]/<project>[/<dataset>][?credentials_file=<path>][&access_token=<token>][&location=<location>][&scheme=<http\|https>][&timeout_ms=<ms>]`                                                                                                       |
| brotli¹            | `brotli://<file>`                                                                                                                                                                                                                                                          |
| bzip2¹             | `bzip2://<file>`                                                                                                                                                                                                                                                           |
| cassandra          | `cassandra://[<user>:<password>@]<host>[:<port>]/[<keyspace>][?node=<host>[:<port>]][&datacenter=<dc>][&sslmode=<disable\|verify-full>][&ssl_ca=<pem-file>][&ssl_cert=<pem-file>&ssl_key=<pem-file>]`                                                                     |
| clickhouse         | `clickhouse://[<user>[:<password>]@][<host>[:<port>]][/<database>][?access_token=<token>][&scheme=<http\|https>]`                                                                                                                                                          |
| cockroachdb (sqlx) | `cockroachdb://<user>[:<password>]@<host>[:<port>]/<database>`                                                                                                                                                                                                             |
| cratedb (sqlx)     | `cratedb://<user>[:<password>]@<host>[:<port>]/<database>`                                                                                                                                                                                                                 |
| csv (polars)       | `csv://<file>[?has_header=<true\|false>][&quote=<char>][&skip_rows=<n>]`                                                                                                                                                                                                   |
| databricks         | `databricks://[:<token>@]<host>[:<port>][/<catalog>[/<schema>]]?warehouse_id=<id>[&token=<token>][&http_path=<path>][&scheme=<http\|https>][&wait_timeout=<secs>]`                                                                                                         |
| delimited (polars) | `delimited://<file>[?separator=<char>][&has_header=<true\|false>][&quote=<char>][&skip_rows=<n>]`                                                                                                                                                                          |
| duckdb             | `duckdb://[<file>]`                                                                                                                                                                                                                                                        |
| dynamodb           | `dynamodb://[<access_key_id>:<secret_access_key>@][<host>[:<port>]][?region=<region>][&session_token=<token>][&scheme=<http\|https>]`                                                                                                                                      |
| excel (polars)     | `excel://<file>[?has_header=<true\|false>][&skip_rows=<n>]`                                                                                                                                                                                                                |
| file¹              | `file://<file>`                                                                                                                                                                                                                                                            |
| flightsql          | `flightsql://[<user>[:<password>]@]<host>[:<port>][?scheme=<http\|https>]`                                                                                                                                                                                                 |
| fwf (polars)       | `fwf://<file>?widths=<widths>[&headers=<headers>]`                                                                                                                                                                                                                         |
| gzip¹              | `gzip://<file>`                                                                                                                                                                                                                                                            |
| h2 (JDBC)          | `h2:[<database>]`                                                                                                                                                                                                                                                          |
| http¹              | `http://<path>[?_headers=<headers>]`                                                                                                                                                                                                                                       |
| https¹             | `https://<path>[?_headers=<headers>]`                                                                                                                                                                                                                                      |
| jdbc               | `jdbc:<subprotocol>:<database>[?dependency=<group:artifact:version>][&classpath=<paths>][&driver=<class>]`                                                                                                                                                                 |
| json (polars)      | `json://<file>[?ignore_errors=<true\|false>][&infer_schema_length=<n>]`                                                                                                                                                                                                    |
| jsonl (polars)     | `jsonl://<file>[?ignore_errors=<true\|false>][&infer_schema_length=<n>]`                                                                                                                                                                                                   |
| lz4¹               | `lz4://<file>`                                                                                                                                                                                                                                                             |
| mariadb (sqlx)     | `mariadb://<user>[:<password>]@<host>[:<port>]/<database>`                                                                                                                                                                                                                 |
| mysql (sqlx)       | `mysql://<user>[:<password>]@<host>[:<port>]/<database>`                                                                                                                                                                                                                   |
| ods (polars)       | `ods://<file>[?has_header=<true\|false>][&skip_rows=<n>]`                                                                                                                                                                                                                  |
| orc (polars)       | `orc://<file>`                                                                                                                                                                                                                                                             |
| parquet (polars)   | `parquet://<file>`                                                                                                                                                                                                                                                         |
| postgres           | `postgres://[<user>[:<password>]@][<host>[:<port>]][/<database>][?embedded=true]`                                                                                                                                                                                          |
| postgresql (sqlx)  | `postgresql://[<user>[:<password>]@][<host>[:<port>]][/<database>][?embedded=true]`                                                                                                                                                                                        |
| redshift (sqlx)    | `redshift://<user>[:<password>]@<host>[:<port>]/<database>`                                                                                                                                                                                                                |
| rusqlite           | `rusqlite://[<file>]`                                                                                                                                                                                                                                                      |
| s3¹                | `s3://[<access_key_id>:<secret_access_key>@]<bucket>/<object>[?region=<region>][&session_token=<token>]` or `s3://[<access_key_id>:<secret_access_key>@]<host>[:<port>]/<bucket>/<object>?scheme=<http\|https>[&force_path_style=<true\|false>]`                             |
| scylladb           | `scylladb://[<user>:<password>@]<host>[:<port>]/[<keyspace>][?node=<host>[:<port>]][&datacenter=<dc>][&sslmode=<disable\|verify-full>][&ssl_ca=<pem-file>][&ssl_cert=<pem-file>&ssl_key=<pem-file>][&client_route=<connection-id>]`                                        |
| snowflake          | `snowflake://<user>[:<oauth-token>]@<account>.snowflakecomputing.com/[?private_key_file=<path>&public_key_file=<path>]`                                                                                                                                                    |
| sqlite (sqlx)      | `sqlite://[<file>][?<options>]`                                                                                                                                                                                                                                            |
| sqlserver          | `sqlserver://[<user>[:<password>]@]<host>[:<port>][/<database>][?ApplicationName=<name>][&encrypt=(true\|false\|yes\|no\|DANGER_PLAINTEXT)][&TrustServerCertificate=(true\|false\|yes\|no)][&TrustServerCertificateCA=<path>][&IntegratedSecurity=(true\|false\|yes\|no)]` |
| trino              | `trino://[<user>[:<password>]@]<host>[:<port>][/<catalog>[/<schema>]][?scheme=<http\|https>][&source=<source>][&time_zone=<tz>][&access_token=<token>]`                                                                                                                      |
| tsv (polars)       | `tsv://<file>[?has_header=<true\|false>][&quote=<char>][&skip_rows=<n>]`                                                                                                                                                                                                   |
| xml (polars)       | `xml://<file>[?ignore_errors=<true\|false>][&infer_schema_length=<n>]`                                                                                                                                                                                                     |
| xz¹                | `xz://<file>`                                                                                                                                                                                                                                                              |
| yaml (polars)      | `yaml://<file>[?ignore_errors=<true\|false>][&infer_schema_length=<n>]`                                                                                                                                                                                                    |
| zstd¹              | `zstd://<file>`                                                                                                                                                                                                                                                            |

¹ The driver automatically detects the underlying file format and delegates to the matching driver.

## License

Licensed under either of:

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE) or <http://www.apache.org/licenses/LICENSE-2.0>)
- MIT license ([LICENSE-MIT](LICENSE-MIT) or <http://opensource.org/licenses/MIT>)

at your option.

## Contributing

Contributions are welcome! See [CONTRIBUTING.md](CONTRIBUTING.md) for setup instructions, translation
guidelines, and pull request checks.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in the work by you, as
defined in the Apache-2.0 license, shall be dual licensed as above, without any additional terms or conditions.

---

**Need help?** Check out the [documentation](https://theseus-rs.github.io/rsql/rsql_cli/)
or [open an issue](https://github.com/theseus-rs/rsql/issues) on GitHub.
