# Introduction

Welcome to `rsql`, a powerful and flexible command-line SQL interface for working with data from a
wide variety of sources. Whether you are a data engineer, analyst, or developer, `rsql` is designed
to make querying, transforming, and exploring data fast and productive.

## What is rsql?

`rsql` is a cross-platform CLI tool that supports **40+ data sources and formats** (42 drivers in
total), including:

- **Relational, analytical, and NoSQL databases:** PostgreSQL (`postgres` and `postgresql`), MySQL,
  MariaDB, SQL Server, CockroachDB, CrateDB, Amazon Redshift, ClickHouse, ScyllaDB, Snowflake,
  DynamoDB, DuckDB, H2, SQLite (`rusqlite` and `sqlite`), and any Java database via the
  [JDBC driver](../chapter3/jdbc.md), which runs Java drivers inside `rsql` and resolves Maven
  dependencies automatically.
- **Structured data files:** CSV, TSV, delimited text, fixed-width text, JSON, JSON Lines, Parquet,
  Arrow IPC, Avro, ORC, Excel, OpenDocument Spreadsheet (ODS), XML, and YAML.
- **Cloud and remote resources:** Amazon S3 (and S3-compatible object storage), HTTP/HTTPS
  endpoints, Apache Arrow FlightSQL, and automatic local `file://` format detection.
- **Compression formats:** Brotli, Bzip2, Gzip, LZ4, XZ, and Zstandard, automatically decompressed
  and delegated to the underlying data driver.

Query results can be rendered in **15 output formats** (`psql`, `unicode`, `ascii`, `plain`,
`sqlite`, `expanded`, `markdown`, `html`, `csv`, `tsv`, `json`, `jsonl`, `columnar`, `xml`, and
`yaml`) with syntax highlighting and customizable themes. The CLI is also localized in **100+
locales (114 languages)** for commands, messages, and number formatting.

## Why use rsql?

- **Unified SQL interface:** Query databases, local files, compressed archives, and remote services
  with a consistent SQL workflow.
- **Automation & AI Agents:** Integrate cleanly with shell scripts, pipes, `.env` files, CI/CD
  pipelines, and [LLM coding agents](../chapter1/llm-agents.md) with automatic agent detection,
  read-only guardrails, OS-keystore connection profiles, and compact `columnar` JSON output.
- **Productivity:** Interactive REPL with smart SQL completions, command history, inline hints,
  Emacs/Vi editing modes, and syntax highlighting.
- **Portability:** Prebuilt binaries for Linux, macOS, and Windows across multiple CPU
  architectures, plus an embedded in-memory SQLite default so you can start querying immediately.
- **Extensibility:** Customize output formats, color themes, command prefixes, and defaults in
  `rsql.toml` or via environment variables.

## When to use rsql?

- When you need to quickly query or transform data from different databases and file formats without
  switching tools.
- When you want to automate data tasks in scripts or CI/CD pipelines.
- When you need a lightweight, installable SQL client for local or remote databases.
- When you want to give an LLM or AI coding agent safe, token-efficient SQL access to databases and
  data files (see [Using rsql with LLM Agents](../chapter1/llm-agents.md)).
- When you want to explore, analyze, or export data in human-readable or machine-readable formats.

Continue to [Getting Started](../chapter1/index.md) to install `rsql`, run your first query, and
explore CLI options, output formats, and scripting workflows.
