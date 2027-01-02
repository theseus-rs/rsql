# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## `rsql_cli` - [0.22.0](https://github.com/theseus-rs/rsql/compare/v0.21.0...v0.22.0) - 2027-01-02

### Added
- add Databricks SQL driver
- add Google BigQuery driver
- add Amazon Athena driver
- add Trino driver
- add Apache Cassandra driver
- add one-shot .schema JSON/DDL export, .profile, and .sample commands
- add named connection profiles with OS keystore secret storage
- add agent-friendly CLI guardrails, truncation signaling, and columnar JSON format
- add AI coding agent auto-detection for the CLI
- add driver-native transactions with drop rollback and pool dirty-connection cleanup
- *(pool)* add after_connect hooks, full-acquire timeouts, background idle reaping, and Pool::close()
- populate sqlx decoder cache on miss and bring sqlserver/scylladb to OLTP parity
- *(postgres)* wire real TLS via tokio-postgres-rustls and postgres-native-tls

### Fixed
- *(core)* disable indicatif progress layer on non-tty stderr
- harden Polars param substitution, schema cache invalidation, and columnar JSON/cursor handling
- typed Null, Json/Jsonb, Array, Timestamp param binding and SQL-aware ? placeholders
- refresh metadata cache timestamp after fetching

### Other
- expand coverage for database drivers, CLI, and REPL
- improve cross-platform CLI and REPL startup times
- add LLM agent usage guide and sync CLI docs
- Merge branch 'main' into feat/driver-trino
- Merge pull request #439 from theseus-rs/feat/driver-cassandra
- remove all use of the anyhow crate
- increase code coverage above 95% and enforce minimum in codecov
- review and improve workspace documentation
- update to rust 1.100.1, update dependencies, and enable strict clippy lints
- update to rust 1.99.1
- update crate documentation
- zero-cost typed result processing, columnar decoding, and streaming formatters
- redesign drivers for streaming, zero-copy access, and lower RSS
- update dependencies and cargo-dist
- add SQLite JNI JDBC integration tests and increase coverage
- Merge pull request #434 from theseus-rs/feat/postgres-tls

## `rsql_repl` - [0.22.0](https://github.com/theseus-rs/rsql/compare/rsql_repl-v0.21.0...rsql_repl-v0.22.0) - 2027-01-02

### Added
- add Databricks SQL driver
- add Google BigQuery driver
- add Amazon Athena driver
- add Trino driver
- add Apache Cassandra driver
- add one-shot .schema JSON/DDL export, .profile, and .sample commands
- add named connection profiles with OS keystore secret storage
- add agent-friendly CLI guardrails, truncation signaling, and columnar JSON format

### Other
- expand coverage for database drivers, CLI, and REPL
- improve cross-platform CLI and REPL startup times
- Merge branch 'main' into feat/driver-trino
- Merge pull request #439 from theseus-rs/feat/driver-cassandra
- remove all use of the anyhow crate
- zero-cost typed result processing, columnar decoding, and streaming formatters
- increase code coverage above 95% and enforce minimum in codecov
- redesign drivers for streaming, zero-copy access, and lower RSS
- review and improve workspace documentation
- update to rust 1.100.1, update dependencies, and enable strict clippy lints
- update to rust 1.99.1
- update crate documentation

## `rsql_core` - [0.22.0](https://github.com/theseus-rs/rsql/compare/rsql_core-v0.21.0...rsql_core-v0.22.0) - 2027-01-02

### Added
- add named connection profiles with OS keystore secret storage
- add agent-friendly CLI guardrails, truncation signaling, and columnar JSON format
- add AI coding agent auto-detection for the CLI

### Fixed
- *(core)* disable indicatif progress layer on non-tty stderr

### Other
- expand coverage for database drivers, CLI, and REPL
- improve cross-platform CLI and REPL startup times
- remove all use of the anyhow crate
- increase code coverage above 95% and enforce minimum in codecov
- review and improve workspace documentation
- update to rust 1.100.1, update dependencies, and enable strict clippy lints
- update to rust 1.99.1
- update crate documentation

## `rsql_formatters` - [0.22.0](https://github.com/theseus-rs/rsql/compare/rsql_formatters-v0.21.0...rsql_formatters-v0.22.0) - 2027-01-02

### Added
- add one-shot .schema JSON/DDL export, .profile, and .sample commands
- add agent-friendly CLI guardrails, truncation signaling, and columnar JSON format

### Fixed
- harden Polars param substitution, schema cache invalidation, and columnar JSON/cursor handling
- typed Null, Json/Jsonb, Array, Timestamp param binding and SQL-aware ? placeholders

### Other
- expand coverage for database drivers, CLI, and REPL
- improve cross-platform CLI and REPL startup times
- remove all use of the anyhow crate
- zero-cost typed result processing, columnar decoding, and streaming formatters
- increase code coverage above 95% and enforce minimum in codecov
- redesign drivers for streaming, zero-copy access, and lower RSS
- review and improve workspace documentation
- update dependencies and cargo-dist
- update to rust 1.100.1, update dependencies, and enable strict clippy lints
- update to rust 1.99.1
- update crate documentation

## `rsql_drivers` - [0.22.0](https://github.com/theseus-rs/rsql/compare/rsql_drivers-v0.21.0...rsql_drivers-v0.22.0) - 2027-01-02

### Added
- add Databricks SQL driver
- add Google BigQuery driver
- add Amazon Athena driver
- add Trino driver
- add Apache Cassandra driver
- add agent-friendly CLI guardrails, truncation signaling, and columnar JSON format

### Fixed
- harden Polars param substitution, schema cache invalidation, and columnar JSON/cursor handling

### Other
- expand coverage for database drivers, CLI, and REPL
- Merge branch 'main' into feat/driver-trino
- zero-cost typed result processing, columnar decoding, and streaming formatters
- redesign drivers for streaming, zero-copy access, and lower RSS
- review and improve workspace documentation
- update to rust 1.100.1, update dependencies, and enable strict clippy lints
- update crate documentation

## `rsql_driver_zstd` - [0.22.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_zstd-v0.21.0...rsql_driver_zstd-v0.22.0) - 2027-01-02

### Other
- expand coverage for database drivers, CLI, and REPL
- zero-cost typed result processing, columnar decoding, and streaming formatters
- increase code coverage above 95% and enforce minimum in codecov
- redesign drivers for streaming, zero-copy access, and lower RSS
- review and improve workspace documentation
- update to rust 1.100.1, update dependencies, and enable strict clippy lints
- update crate documentation

## `rsql_driver_yaml` - [0.22.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_yaml-v0.21.0...rsql_driver_yaml-v0.22.0) - 2027-01-02

### Other
- expand coverage for database drivers, CLI, and REPL
- zero-cost typed result processing, columnar decoding, and streaming formatters
- increase code coverage above 95% and enforce minimum in codecov
- redesign drivers for streaming, zero-copy access, and lower RSS
- review and improve workspace documentation
- update to rust 1.100.1, update dependencies, and enable strict clippy lints
- update crate documentation

## `rsql_driver_xz` - [0.22.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_xz-v0.21.0...rsql_driver_xz-v0.22.0) - 2027-01-02

### Other
- expand coverage for database drivers, CLI, and REPL
- zero-cost typed result processing, columnar decoding, and streaming formatters
- increase code coverage above 95% and enforce minimum in codecov
- redesign drivers for streaming, zero-copy access, and lower RSS
- review and improve workspace documentation
- update to rust 1.100.1, update dependencies, and enable strict clippy lints
- update crate documentation

## `rsql_driver_xml` - [0.22.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_xml-v0.21.0...rsql_driver_xml-v0.22.0) - 2027-01-02

### Other
- expand coverage for database drivers, CLI, and REPL
- zero-cost typed result processing, columnar decoding, and streaming formatters
- increase code coverage above 95% and enforce minimum in codecov
- redesign drivers for streaming, zero-copy access, and lower RSS
- review and improve workspace documentation
- update to rust 1.100.1, update dependencies, and enable strict clippy lints
- update crate documentation

## `rsql_driver_tsv` - [0.22.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_tsv-v0.21.0...rsql_driver_tsv-v0.22.0) - 2027-01-02

### Other
- zero-cost typed result processing, columnar decoding, and streaming formatters
- redesign drivers for streaming, zero-copy access, and lower RSS
- review and improve workspace documentation
- update to rust 1.100.1, update dependencies, and enable strict clippy lints
- update crate documentation

## `rsql_driver_trino` - [0.22.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_trino-v0.21.0...rsql_driver_trino-v0.22.0) - 2027-01-02

### Added
- add Trino driver

### Other
- expand coverage for database drivers, CLI, and REPL

## `rsql_driver_sqlserver` - [0.22.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_sqlserver-v0.21.0...rsql_driver_sqlserver-v0.22.0) - 2027-01-02

### Added
- populate sqlx decoder cache on miss and bring sqlserver/scylladb to OLTP parity
- add driver-native transactions with drop rollback and pool dirty-connection cleanup

### Fixed
- typed Null, Json/Jsonb, Array, Timestamp param binding and SQL-aware ? placeholders

### Other
- expand coverage for database drivers, CLI, and REPL
- improve cross-platform CLI and REPL startup times
- remove all use of the anyhow crate
- zero-cost typed result processing, columnar decoding, and streaming formatters
- redesign drivers for streaming, zero-copy access, and lower RSS
- review and improve workspace documentation
- update to rust 1.100.1, update dependencies, and enable strict clippy lints
- update crate documentation

## `rsql_driver_snowflake` - [0.22.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_snowflake-v0.21.0...rsql_driver_snowflake-v0.22.0) - 2027-01-02

### Other
- expand coverage for database drivers, CLI, and REPL
- zero-cost typed result processing, columnar decoding, and streaming formatters
- increase code coverage above 95% and enforce minimum in codecov
- redesign drivers for streaming, zero-copy access, and lower RSS
- review and improve workspace documentation
- update to rust 1.100.1, update dependencies, and enable strict clippy lints
- update crate documentation

## `rsql_driver_s3` - [0.22.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_s3-v0.21.0...rsql_driver_s3-v0.22.0) - 2027-01-02

### Other
- expand coverage for database drivers, CLI, and REPL
- zero-cost typed result processing, columnar decoding, and streaming formatters
- increase code coverage above 95% and enforce minimum in codecov
- redesign drivers for streaming, zero-copy access, and lower RSS
- review and improve workspace documentation
- update to rust 1.100.1, update dependencies, and enable strict clippy lints
- update crate documentation

## `rsql_driver_rusqlite` - [0.22.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_rusqlite-v0.21.0...rsql_driver_rusqlite-v0.22.0) - 2027-01-02

### Added
- add driver-native transactions with drop rollback and pool dirty-connection cleanup

### Fixed
- harden Polars param substitution, schema cache invalidation, and columnar JSON/cursor handling

### Other
- expand coverage for database drivers, CLI, and REPL
- zero-cost typed result processing, columnar decoding, and streaming formatters
- redesign drivers for streaming, zero-copy access, and lower RSS
- review and improve workspace documentation
- update dependencies and cargo-dist
- update to rust 1.100.1, update dependencies, and enable strict clippy lints
- update crate documentation

## `rsql_driver_sqlite` - [0.22.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_sqlite-v0.21.0...rsql_driver_sqlite-v0.22.0) - 2027-01-02

### Added
- populate sqlx decoder cache on miss and bring sqlserver/scylladb to OLTP parity
- add driver-native transactions with drop rollback and pool dirty-connection cleanup

### Fixed
- harden Polars param substitution, schema cache invalidation, and columnar JSON/cursor handling

### Other
- expand coverage for database drivers, CLI, and REPL
- zero-cost typed result processing, columnar decoding, and streaming formatters
- redesign drivers for streaming, zero-copy access, and lower RSS
- review and improve workspace documentation
- update to rust 1.100.1, update dependencies, and enable strict clippy lints
- update crate documentation

## `rsql_driver_redshift` - [0.22.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_redshift-v0.21.0...rsql_driver_redshift-v0.22.0) - 2027-01-02

### Added
- add driver-native transactions with drop rollback and pool dirty-connection cleanup

### Other
- expand coverage for database drivers, CLI, and REPL
- remove all use of the anyhow crate
- zero-cost typed result processing, columnar decoding, and streaming formatters
- redesign drivers for streaming, zero-copy access, and lower RSS
- review and improve workspace documentation
- update to rust 1.100.1, update dependencies, and enable strict clippy lints
- update crate documentation

## `rsql_driver_postgres` - [0.22.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_postgres-v0.21.0...rsql_driver_postgres-v0.22.0) - 2027-01-02

### Added
- *(postgres)* wire real TLS via tokio-postgres-rustls and postgres-native-tls
- add driver-native transactions with drop rollback and pool dirty-connection cleanup

### Fixed
- harden Polars param substitution, schema cache invalidation, and columnar JSON/cursor handling
- typed Null, Json/Jsonb, Array, Timestamp param binding and SQL-aware ? placeholders

### Other
- expand coverage for database drivers, CLI, and REPL
- remove all use of the anyhow crate
- Merge pull request #434 from theseus-rs/feat/postgres-tls
- zero-cost typed result processing, columnar decoding, and streaming formatters
- increase code coverage above 95% and enforce minimum in codecov
- redesign drivers for streaming, zero-copy access, and lower RSS
- review and improve workspace documentation
- update dependencies and cargo-dist
- update to rust 1.100.1, update dependencies, and enable strict clippy lints
- update to rust 1.99.1
- update crate documentation

## `rsql_driver_parquet` - [0.22.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_parquet-v0.21.0...rsql_driver_parquet-v0.22.0) - 2027-01-02

### Other
- expand coverage for database drivers, CLI, and REPL
- zero-cost typed result processing, columnar decoding, and streaming formatters
- redesign drivers for streaming, zero-copy access, and lower RSS
- review and improve workspace documentation
- update to rust 1.100.1, update dependencies, and enable strict clippy lints
- update crate documentation

## `rsql_driver_orc` - [0.22.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_orc-v0.21.0...rsql_driver_orc-v0.22.0) - 2027-01-02

### Other
- expand coverage for database drivers, CLI, and REPL
- zero-cost typed result processing, columnar decoding, and streaming formatters
- redesign drivers for streaming, zero-copy access, and lower RSS
- review and improve workspace documentation
- update dependencies and cargo-dist
- update to rust 1.100.1, update dependencies, and enable strict clippy lints
- update crate documentation

## `rsql_driver_ods` - [0.22.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_ods-v0.21.0...rsql_driver_ods-v0.22.0) - 2027-01-02

### Other
- zero-cost typed result processing, columnar decoding, and streaming formatters
- redesign drivers for streaming, zero-copy access, and lower RSS
- review and improve workspace documentation
- update to rust 1.100.1, update dependencies, and enable strict clippy lints
- update crate documentation

## `rsql_driver_mariadb` - [0.22.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_mariadb-v0.21.0...rsql_driver_mariadb-v0.22.0) - 2027-01-02

### Other
- expand coverage for database drivers, CLI, and REPL
- remove all use of the anyhow crate
- zero-cost typed result processing, columnar decoding, and streaming formatters
- redesign drivers for streaming, zero-copy access, and lower RSS
- review and improve workspace documentation
- update to rust 1.100.1, update dependencies, and enable strict clippy lints
- update crate documentation

## `rsql_driver_mysql` - [0.22.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_mysql-v0.21.0...rsql_driver_mysql-v0.22.0) - 2027-01-02

### Added
- populate sqlx decoder cache on miss and bring sqlserver/scylladb to OLTP parity
- add driver-native transactions with drop rollback and pool dirty-connection cleanup

### Fixed
- harden Polars param substitution, schema cache invalidation, and columnar JSON/cursor handling
- typed Null, Json/Jsonb, Array, Timestamp param binding and SQL-aware ? placeholders

### Other
- expand coverage for database drivers, CLI, and REPL
- improve cross-platform CLI and REPL startup times
- remove all use of the anyhow crate
- zero-cost typed result processing, columnar decoding, and streaming formatters
- redesign drivers for streaming, zero-copy access, and lower RSS
- review and improve workspace documentation
- update to rust 1.100.1, update dependencies, and enable strict clippy lints
- update crate documentation

## `rsql_driver_lz4` - [0.22.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_lz4-v0.21.0...rsql_driver_lz4-v0.22.0) - 2027-01-02

### Other
- expand coverage for database drivers, CLI, and REPL
- zero-cost typed result processing, columnar decoding, and streaming formatters
- increase code coverage above 95% and enforce minimum in codecov
- redesign drivers for streaming, zero-copy access, and lower RSS
- review and improve workspace documentation
- update to rust 1.100.1, update dependencies, and enable strict clippy lints
- update crate documentation

## `rsql_driver_jsonl` - [0.22.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_jsonl-v0.21.0...rsql_driver_jsonl-v0.22.0) - 2027-01-02

### Other
- expand coverage for database drivers, CLI, and REPL
- zero-cost typed result processing, columnar decoding, and streaming formatters
- increase code coverage above 95% and enforce minimum in codecov
- redesign drivers for streaming, zero-copy access, and lower RSS
- review and improve workspace documentation
- update to rust 1.100.1, update dependencies, and enable strict clippy lints
- update crate documentation

## `rsql_driver_json` - [0.22.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_json-v0.21.0...rsql_driver_json-v0.22.0) - 2027-01-02

### Other
- expand coverage for database drivers, CLI, and REPL
- zero-cost typed result processing, columnar decoding, and streaming formatters
- increase code coverage above 95% and enforce minimum in codecov
- redesign drivers for streaming, zero-copy access, and lower RSS
- review and improve workspace documentation
- update to rust 1.100.1, update dependencies, and enable strict clippy lints
- update crate documentation

## `rsql_driver_http` - [0.22.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_http-v0.21.0...rsql_driver_http-v0.22.0) - 2027-01-02

### Other
- zero-cost typed result processing, columnar decoding, and streaming formatters
- redesign drivers for streaming, zero-copy access, and lower RSS
- review and improve workspace documentation
- update to rust 1.100.1, update dependencies, and enable strict clippy lints
- update crate documentation

## `rsql_driver_https` - [0.22.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_https-v0.21.0...rsql_driver_https-v0.22.0) - 2027-01-02

### Other
- expand coverage for database drivers, CLI, and REPL
- zero-cost typed result processing, columnar decoding, and streaming formatters
- increase code coverage above 95% and enforce minimum in codecov
- redesign drivers for streaming, zero-copy access, and lower RSS
- review and improve workspace documentation
- update dependencies and cargo-dist
- update to rust 1.100.1, update dependencies, and enable strict clippy lints
- update crate documentation

## `rsql_driver_h2` - [0.22.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_h2-v0.21.0...rsql_driver_h2-v0.22.0) - 2027-01-02

### Other
- expand coverage for database drivers, CLI, and REPL
- remove all use of the anyhow crate
- zero-cost typed result processing, columnar decoding, and streaming formatters
- redesign drivers for streaming, zero-copy access, and lower RSS
- review and improve workspace documentation
- update to rust 1.100.1, update dependencies, and enable strict clippy lints
- update crate documentation

## `rsql_driver_jdbc` - [0.22.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_jdbc-v0.21.0...rsql_driver_jdbc-v0.22.0) - 2027-01-02

### Fixed
- harden Polars param substitution, schema cache invalidation, and columnar JSON/cursor handling
- typed Null, Json/Jsonb, Array, Timestamp param binding and SQL-aware ? placeholders

### Other
- expand coverage for database drivers, CLI, and REPL
- remove all use of the anyhow crate
- zero-cost typed result processing, columnar decoding, and streaming formatters
- redesign drivers for streaming, zero-copy access, and lower RSS
- add SQLite JNI JDBC integration tests and increase coverage
- review and improve workspace documentation
- update dependencies and cargo-dist
- update to rust 1.100.1, update dependencies, and enable strict clippy lints
- update to rust 1.99.1
- update crate documentation

## `rsql_driver_gzip` - [0.22.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_gzip-v0.21.0...rsql_driver_gzip-v0.22.0) - 2027-01-02

### Other
- expand coverage for database drivers, CLI, and REPL
- zero-cost typed result processing, columnar decoding, and streaming formatters
- increase code coverage above 95% and enforce minimum in codecov
- redesign drivers for streaming, zero-copy access, and lower RSS
- review and improve workspace documentation
- update to rust 1.100.1, update dependencies, and enable strict clippy lints
- update crate documentation

## `rsql_driver_fwf` - [0.22.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_fwf-v0.21.0...rsql_driver_fwf-v0.22.0) - 2027-01-02

### Other
- expand coverage for database drivers, CLI, and REPL
- zero-cost typed result processing, columnar decoding, and streaming formatters
- increase code coverage above 95% and enforce minimum in codecov
- redesign drivers for streaming, zero-copy access, and lower RSS
- review and improve workspace documentation
- update to rust 1.100.1, update dependencies, and enable strict clippy lints
- update crate documentation

## `rsql_driver_flightsql` - [0.22.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_flightsql-v0.21.0...rsql_driver_flightsql-v0.22.0) - 2027-01-02

### Fixed
- harden Polars param substitution, schema cache invalidation, and columnar JSON/cursor handling

### Other
- expand coverage for database drivers, CLI, and REPL
- remove all use of the anyhow crate
- zero-cost typed result processing, columnar decoding, and streaming formatters
- increase code coverage above 95% and enforce minimum in codecov
- redesign drivers for streaming, zero-copy access, and lower RSS
- review and improve workspace documentation
- update to rust 1.100.1, update dependencies, and enable strict clippy lints
- update crate documentation

## `rsql_driver_file` - [0.22.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_file-v0.21.0...rsql_driver_file-v0.22.0) - 2027-01-02

### Other
- zero-cost typed result processing, columnar decoding, and streaming formatters
- increase code coverage above 95% and enforce minimum in codecov
- redesign drivers for streaming, zero-copy access, and lower RSS
- review and improve workspace documentation
- update to rust 1.100.1, update dependencies, and enable strict clippy lints
- update crate documentation

## `rsql_driver_excel` - [0.22.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_excel-v0.21.0...rsql_driver_excel-v0.22.0) - 2027-01-02

### Other
- expand coverage for database drivers, CLI, and REPL
- zero-cost typed result processing, columnar decoding, and streaming formatters
- increase code coverage above 95% and enforce minimum in codecov
- redesign drivers for streaming, zero-copy access, and lower RSS
- review and improve workspace documentation
- update to rust 1.100.1, update dependencies, and enable strict clippy lints
- update crate documentation

## `rsql_driver_dynamodb` - [0.22.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_dynamodb-v0.21.0...rsql_driver_dynamodb-v0.22.0) - 2027-01-02

### Other
- expand coverage for database drivers, CLI, and REPL
- zero-cost typed result processing, columnar decoding, and streaming formatters
- increase code coverage above 95% and enforce minimum in codecov
- redesign drivers for streaming, zero-copy access, and lower RSS
- review and improve workspace documentation
- update to rust 1.100.1, update dependencies, and enable strict clippy lints
- update crate documentation

## `rsql_driver_duckdb` - [0.22.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_duckdb-v0.21.0...rsql_driver_duckdb-v0.22.0) - 2027-01-02

### Added
- add driver-native transactions with drop rollback and pool dirty-connection cleanup

### Other
- expand coverage for database drivers, CLI, and REPL
- improve cross-platform CLI and REPL startup times
- zero-cost typed result processing, columnar decoding, and streaming formatters
- increase code coverage above 95% and enforce minimum in codecov
- redesign drivers for streaming, zero-copy access, and lower RSS
- review and improve workspace documentation
- update to rust 1.100.1, update dependencies, and enable strict clippy lints
- update crate documentation

## `rsql_driver_databricks` - [0.22.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_databricks-v0.21.0...rsql_driver_databricks-v0.22.0) - 2027-01-02

### Added
- add Databricks SQL driver

### Other
- expand coverage for database drivers, CLI, and REPL

## `rsql_driver_cratedb` - [0.22.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_cratedb-v0.21.0...rsql_driver_cratedb-v0.22.0) - 2027-01-02

### Added
- add driver-native transactions with drop rollback and pool dirty-connection cleanup

### Other
- expand coverage for database drivers, CLI, and REPL
- remove all use of the anyhow crate
- zero-cost typed result processing, columnar decoding, and streaming formatters
- redesign drivers for streaming, zero-copy access, and lower RSS
- review and improve workspace documentation
- update to rust 1.100.1, update dependencies, and enable strict clippy lints
- update crate documentation

## `rsql_driver_cockroachdb` - [0.22.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_cockroachdb-v0.21.0...rsql_driver_cockroachdb-v0.22.0) - 2027-01-02

### Other
- remove all use of the anyhow crate
- zero-cost typed result processing, columnar decoding, and streaming formatters
- redesign drivers for streaming, zero-copy access, and lower RSS
- review and improve workspace documentation
- update to rust 1.100.1, update dependencies, and enable strict clippy lints
- update crate documentation

## `rsql_driver_postgresql` - [0.22.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_postgresql-v0.21.0...rsql_driver_postgresql-v0.22.0) - 2027-01-02

### Added
- populate sqlx decoder cache on miss and bring sqlserver/scylladb to OLTP parity
- add driver-native transactions with drop rollback and pool dirty-connection cleanup

### Fixed
- harden Polars param substitution, schema cache invalidation, and columnar JSON/cursor handling
- typed Null, Json/Jsonb, Array, Timestamp param binding and SQL-aware ? placeholders

### Other
- expand coverage for database drivers, CLI, and REPL
- improve cross-platform CLI and REPL startup times
- zero-cost typed result processing, columnar decoding, and streaming formatters
- increase code coverage above 95% and enforce minimum in codecov
- redesign drivers for streaming, zero-copy access, and lower RSS
- review and improve workspace documentation
- update to rust 1.100.1, update dependencies, and enable strict clippy lints
- update to rust 1.99.1
- update crate documentation

## `rsql_driver_clickhouse` - [0.22.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_clickhouse-v0.21.0...rsql_driver_clickhouse-v0.22.0) - 2027-01-02

### Fixed
- harden Polars param substitution, schema cache invalidation, and columnar JSON/cursor handling

### Other
- expand coverage for database drivers, CLI, and REPL
- remove all use of the anyhow crate
- zero-cost typed result processing, columnar decoding, and streaming formatters
- increase code coverage above 95% and enforce minimum in codecov
- redesign drivers for streaming, zero-copy access, and lower RSS
- review and improve workspace documentation
- update to rust 1.100.1, update dependencies, and enable strict clippy lints
- update crate documentation

## `rsql_driver_cassandra` - [0.22.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_cassandra-v0.21.0...rsql_driver_cassandra-v0.22.0) - 2027-01-02

### Added
- add Apache Cassandra driver

## `rsql_driver_scylladb` - [0.22.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_scylladb-v0.21.0...rsql_driver_scylladb-v0.22.0) - 2027-01-02

### Added
- populate sqlx decoder cache on miss and bring sqlserver/scylladb to OLTP parity

### Fixed
- typed Null, Json/Jsonb, Array, Timestamp param binding and SQL-aware ? placeholders

### Other
- expand coverage for database drivers, CLI, and REPL
- remove all use of the anyhow crate
- zero-cost typed result processing, columnar decoding, and streaming formatters
- increase code coverage above 95% and enforce minimum in codecov
- redesign drivers for streaming, zero-copy access, and lower RSS
- review and improve workspace documentation
- update dependencies and cargo-dist
- update to rust 1.100.1, update dependencies, and enable strict clippy lints
- update crate documentation

## `rsql_driver_bzip2` - [0.22.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_bzip2-v0.21.0...rsql_driver_bzip2-v0.22.0) - 2027-01-02

### Other
- expand coverage for database drivers, CLI, and REPL
- zero-cost typed result processing, columnar decoding, and streaming formatters
- increase code coverage above 95% and enforce minimum in codecov
- redesign drivers for streaming, zero-copy access, and lower RSS
- review and improve workspace documentation
- update to rust 1.100.1, update dependencies, and enable strict clippy lints
- update crate documentation

## `rsql_driver_csv` - [0.22.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_csv-v0.21.0...rsql_driver_csv-v0.22.0) - 2027-01-02

### Other
- zero-cost typed result processing, columnar decoding, and streaming formatters
- redesign drivers for streaming, zero-copy access, and lower RSS
- review and improve workspace documentation
- update to rust 1.100.1, update dependencies, and enable strict clippy lints
- update crate documentation

## `rsql_driver_delimited` - [0.22.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_delimited-v0.21.0...rsql_driver_delimited-v0.22.0) - 2027-01-02

### Other
- expand coverage for database drivers, CLI, and REPL
- zero-cost typed result processing, columnar decoding, and streaming formatters
- increase code coverage above 95% and enforce minimum in codecov
- redesign drivers for streaming, zero-copy access, and lower RSS
- review and improve workspace documentation
- update to rust 1.100.1, update dependencies, and enable strict clippy lints
- update crate documentation

## `rsql_driver_brotli` - [0.22.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_brotli-v0.21.0...rsql_driver_brotli-v0.22.0) - 2027-01-02

### Other
- expand coverage for database drivers, CLI, and REPL
- zero-cost typed result processing, columnar decoding, and streaming formatters
- increase code coverage above 95% and enforce minimum in codecov
- redesign drivers for streaming, zero-copy access, and lower RSS
- review and improve workspace documentation
- update to rust 1.100.1, update dependencies, and enable strict clippy lints
- update crate documentation

## `rsql_driver_bigquery` - [0.22.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_bigquery-v0.21.0...rsql_driver_bigquery-v0.22.0) - 2027-01-02

### Added
- add Google BigQuery driver

### Other
- expand coverage for database drivers, CLI, and REPL

## `rsql_driver_avro` - [0.22.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_avro-v0.21.0...rsql_driver_avro-v0.22.0) - 2027-01-02

### Other
- expand coverage for database drivers, CLI, and REPL
- zero-cost typed result processing, columnar decoding, and streaming formatters
- redesign drivers for streaming, zero-copy access, and lower RSS
- review and improve workspace documentation
- update to rust 1.100.1, update dependencies, and enable strict clippy lints
- update crate documentation

## `rsql_driver_athena` - [0.22.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_athena-v0.21.0...rsql_driver_athena-v0.22.0) - 2027-01-02

### Added
- add Amazon Athena driver

### Other
- expand coverage for database drivers, CLI, and REPL

## `rsql_driver_test_utils` - [0.22.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_test_utils-v0.21.0...rsql_driver_test_utils-v0.22.0) - 2027-01-02

### Other
- review and improve workspace documentation
- update to rust 1.100.1, update dependencies, and enable strict clippy lints
- update crate documentation

## `rsql_driver_arrow` - [0.22.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_arrow-v0.21.0...rsql_driver_arrow-v0.22.0) - 2027-01-02

### Other
- expand coverage for database drivers, CLI, and REPL
- zero-cost typed result processing, columnar decoding, and streaming formatters
- redesign drivers for streaming, zero-copy access, and lower RSS
- review and improve workspace documentation
- update to rust 1.100.1, update dependencies, and enable strict clippy lints
- update crate documentation

## `rsql_driver_polars` - [0.22.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_polars-v0.21.0...rsql_driver_polars-v0.22.0) - 2027-01-02

### Fixed
- harden Polars param substitution, schema cache invalidation, and columnar JSON/cursor handling

### Other
- expand coverage for database drivers, CLI, and REPL
- zero-cost typed result processing, columnar decoding, and streaming formatters
- increase code coverage above 95% and enforce minimum in codecov
- redesign drivers for streaming, zero-copy access, and lower RSS
- review and improve workspace documentation
- update to rust 1.100.1, update dependencies, and enable strict clippy lints
- update crate documentation

## `rsql_driver` - [0.22.0](https://github.com/theseus-rs/rsql/compare/rsql_driver-v0.21.0...rsql_driver-v0.22.0) - 2027-01-02

### Added
- add driver-native transactions with drop rollback and pool dirty-connection cleanup
- *(pool)* add after_connect hooks, full-acquire timeouts, background idle reaping, and Pool::close()
- add one-shot .schema JSON/DDL export, .profile, and .sample commands
- add agent-friendly CLI guardrails, truncation signaling, and columnar JSON format

### Fixed
- harden Polars param substitution, schema cache invalidation, and columnar JSON/cursor handling
- typed Null, Json/Jsonb, Array, Timestamp param binding and SQL-aware ? placeholders
- refresh metadata cache timestamp after fetching

### Other
- expand coverage for database drivers, CLI, and REPL
- remove all use of the anyhow crate
- zero-cost typed result processing, columnar decoding, and streaming formatters
- increase code coverage above 95% and enforce minimum in codecov
- redesign drivers for streaming, zero-copy access, and lower RSS
- review and improve workspace documentation
- update to rust 1.100.1, update dependencies, and enable strict clippy lints
- update crate documentation

## `rsql_driver_macros` - [0.22.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_macros-v0.21.0...rsql_driver_macros-v0.22.0) - 2027-01-02

### Other
- expand coverage for database drivers, CLI, and REPL
- zero-cost typed result processing, columnar decoding, and streaming formatters
- redesign drivers for streaming, zero-copy access, and lower RSS

## `rsql_cli` - [0.21.0](https://github.com/theseus-rs/rsql/compare/v0.20.0...v0.21.0) - 2026-09-28

### Added
- add jdbc and h2 drivers

### Other
- update dependencies
- update to Rust 1.98.1
- update Cargo.toml dependencies
- refactor FormatterManager initialization

## `rsql_repl` - [0.21.0](https://github.com/theseus-rs/rsql/compare/rsql_repl-v0.20.0...rsql_repl-v0.21.0) - 2026-09-28

### Added
- add jdbc and h2 drivers

### Other
- update to Rust 1.98.1
- refactor FormatterManager initialization

## `rsql_core` - [0.21.0](https://github.com/theseus-rs/rsql/compare/rsql_core-v0.20.0...rsql_core-v0.21.0) - 2026-09-28

### Added
- add jdbc and h2 drivers

## `rsql_formatters` - [0.21.0](https://github.com/theseus-rs/rsql/compare/rsql_formatters-v0.20.0...rsql_formatters-v0.21.0) - 2026-09-28

### Other
- update dependencies
- refactor FormatterManager initialization

## `rsql_drivers` - [0.21.0](https://github.com/theseus-rs/rsql/compare/rsql_drivers-v0.20.0...rsql_drivers-v0.21.0) - 2026-09-28

### Added
- add jdbc and h2 drivers

### Other
- update to Rust 1.98.1

## `rsql_driver_zstd` - [0.21.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_zstd-v0.20.0...rsql_driver_zstd-v0.21.0) - 2026-09-28

### Other
- update Cargo.toml dependencies

## `rsql_driver_yaml` - [0.21.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_yaml-v0.20.0...rsql_driver_yaml-v0.21.0) - 2026-09-28

### Other
- update Cargo.toml dependencies

## `rsql_driver_xz` - [0.21.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_xz-v0.20.0...rsql_driver_xz-v0.21.0) - 2026-09-28

### Other
- update Cargo.toml dependencies

## `rsql_driver_xml` - [0.21.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_xml-v0.20.0...rsql_driver_xml-v0.21.0) - 2026-09-28

### Other
- update dependencies

## `rsql_driver_tsv` - [0.21.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_tsv-v0.20.0...rsql_driver_tsv-v0.21.0) - 2026-09-28

### Other
- update Cargo.toml dependencies

## `rsql_driver_sqlserver` - [0.21.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_sqlserver-v0.20.0...rsql_driver_sqlserver-v0.21.0) - 2026-09-28

### Other
- update Cargo.toml dependencies

## `rsql_driver_snowflake` - [0.21.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_snowflake-v0.20.0...rsql_driver_snowflake-v0.21.0) - 2026-09-28

### Other
- update to Rust 1.98.1

## `rsql_driver_scylladb` - [0.21.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_scylladb-v0.20.0...rsql_driver_scylladb-v0.21.0) - 2026-09-28

### Other
- update Cargo.toml dependencies

## `rsql_driver_s3` - [0.21.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_s3-v0.20.0...rsql_driver_s3-v0.21.0) - 2026-09-28

### Added
- add jdbc and h2 drivers

### Other
- update dependencies

## `rsql_driver_rusqlite` - [0.21.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_rusqlite-v0.20.0...rsql_driver_rusqlite-v0.21.0) - 2026-09-28

### Other
- update to Rust 1.98.1

## `rsql_driver_sqlite` - [0.21.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_sqlite-v0.20.0...rsql_driver_sqlite-v0.21.0) - 2026-09-28

### Other
- update Cargo.toml dependencies

## `rsql_driver_redshift` - [0.21.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_redshift-v0.20.0...rsql_driver_redshift-v0.21.0) - 2026-09-28

### Other
- update Cargo.toml dependencies

## `rsql_driver_postgres` - [0.21.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_postgres-v0.20.0...rsql_driver_postgres-v0.21.0) - 2026-09-28

### Added
- add jdbc and h2 drivers

### Other
- update dependencies

## `rsql_driver_parquet` - [0.21.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_parquet-v0.20.0...rsql_driver_parquet-v0.21.0) - 2026-09-28

### Other
- update Cargo.toml dependencies

## `rsql_driver_orc` - [0.21.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_orc-v0.20.0...rsql_driver_orc-v0.21.0) - 2026-09-28

### Other
- update dependencies

## `rsql_driver_ods` - [0.21.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_ods-v0.20.0...rsql_driver_ods-v0.21.0) - 2026-09-28

### Other
- update Cargo.toml dependencies

## `rsql_driver_mariadb` - [0.21.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_mariadb-v0.20.0...rsql_driver_mariadb-v0.21.0) - 2026-09-28

### Other
- update Cargo.toml dependencies

## `rsql_driver_mysql` - [0.21.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_mysql-v0.20.0...rsql_driver_mysql-v0.21.0) - 2026-09-28

### Other
- update Cargo.toml dependencies

## `rsql_driver_lz4` - [0.21.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_lz4-v0.20.0...rsql_driver_lz4-v0.21.0) - 2026-09-28

### Other
- update Cargo.toml dependencies

## `rsql_driver_jsonl` - [0.21.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_jsonl-v0.20.0...rsql_driver_jsonl-v0.21.0) - 2026-09-28

### Other
- update Cargo.toml dependencies

## `rsql_driver_json` - [0.21.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_json-v0.20.0...rsql_driver_json-v0.21.0) - 2026-09-28

### Other
- update Cargo.toml dependencies

## `rsql_driver_http` - [0.21.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_http-v0.20.0...rsql_driver_http-v0.21.0) - 2026-09-28

### Other
- update Cargo.toml dependencies

## `rsql_driver_https` - [0.21.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_https-v0.20.0...rsql_driver_https-v0.21.0) - 2026-09-28

### Other
- update Cargo.toml dependencies

## `rsql_driver_h2` - [0.21.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_h2-v0.20.0...rsql_driver_h2-v0.21.0) - 2026-09-28

### Added
- add jdbc and h2 drivers

## `rsql_driver_jdbc` - [0.21.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_jdbc-v0.20.0...rsql_driver_jdbc-v0.21.0) - 2026-09-28

### Added
- add jdbc and h2 drivers

## `rsql_driver_gzip` - [0.21.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_gzip-v0.20.0...rsql_driver_gzip-v0.21.0) - 2026-09-28

### Other
- update Cargo.toml dependencies

## `rsql_driver_fwf` - [0.21.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_fwf-v0.20.0...rsql_driver_fwf-v0.21.0) - 2026-09-28

### Other
- update Cargo.toml dependencies

## `rsql_driver_flightsql` - [0.21.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_flightsql-v0.20.0...rsql_driver_flightsql-v0.21.0) - 2026-09-28

### Other
- update dependencies

## `rsql_driver_file` - [0.21.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_file-v0.20.0...rsql_driver_file-v0.21.0) - 2026-09-28

### Other
- update Cargo.toml dependencies

## `rsql_driver_excel` - [0.21.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_excel-v0.20.0...rsql_driver_excel-v0.21.0) - 2026-09-28

### Other
- update Cargo.toml dependencies

## `rsql_driver_dynamodb` - [0.21.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_dynamodb-v0.20.0...rsql_driver_dynamodb-v0.21.0) - 2026-09-28

### Other
- update dependencies
- update to Rust 1.98.1

## `rsql_driver_duckdb` - [0.21.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_duckdb-v0.20.0...rsql_driver_duckdb-v0.21.0) - 2026-09-28

### Other
- update to Rust 1.98.1

## `rsql_driver_cratedb` - [0.21.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_cratedb-v0.20.0...rsql_driver_cratedb-v0.21.0) - 2026-09-28

### Other
- update Cargo.toml dependencies

## `rsql_driver_cockroachdb` - [0.21.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_cockroachdb-v0.20.0...rsql_driver_cockroachdb-v0.21.0) - 2026-09-28

### Other
- update Cargo.toml dependencies

## `rsql_driver_postgresql` - [0.21.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_postgresql-v0.20.0...rsql_driver_postgresql-v0.21.0) - 2026-09-28

### Added
- add jdbc and h2 drivers

### Other
- update dependencies

## `rsql_driver_clickhouse` - [0.21.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_clickhouse-v0.20.0...rsql_driver_clickhouse-v0.21.0) - 2026-09-28

### Other
- update Cargo.toml dependencies

## `rsql_driver_bzip2` - [0.21.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_bzip2-v0.20.0...rsql_driver_bzip2-v0.21.0) - 2026-09-28

### Other
- update Cargo.toml dependencies

## `rsql_driver_csv` - [0.21.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_csv-v0.20.0...rsql_driver_csv-v0.21.0) - 2026-09-28

### Other
- update Cargo.toml dependencies

## `rsql_driver_delimited` - [0.21.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_delimited-v0.20.0...rsql_driver_delimited-v0.21.0) - 2026-09-28

### Other
- update Cargo.toml dependencies

## `rsql_driver_brotli` - [0.21.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_brotli-v0.20.0...rsql_driver_brotli-v0.21.0) - 2026-09-28

### Other
- update Cargo.toml dependencies

## `rsql_driver_avro` - [0.21.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_avro-v0.20.0...rsql_driver_avro-v0.21.0) - 2026-09-28

### Other
- update Cargo.toml dependencies

## `rsql_driver_arrow` - [0.21.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_arrow-v0.20.0...rsql_driver_arrow-v0.21.0) - 2026-09-28

### Other
- update Cargo.toml dependencies

## `rsql_driver_polars` - [0.21.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_polars-v0.20.0...rsql_driver_polars-v0.21.0) - 2026-09-28

### Other
- update to Rust 1.98.1

## `rsql_driver` - [0.21.0](https://github.com/theseus-rs/rsql/compare/rsql_driver-v0.20.0...rsql_driver-v0.21.0) - 2026-09-28

### Other
- update Cargo.toml dependencies

## `rsql_cli` - [0.20.0](https://github.com/theseus-rs/rsql/compare/v0.19.4...v0.20.0) - 2026-07-22

### Added
- implement ScyllaDB driver

### Fixed
- correct repl ctrl+c/cmd+c
- remove default tls config from dependant drivers

### Other
- update README.md
- update file_type, i18n_inflector and postgresql_embedded
- update to Rust 1.97.1
- update to sqlx=0.9.0

## `rsql_repl` - [0.20.0](https://github.com/theseus-rs/rsql/compare/rsql_repl-v0.19.4...rsql_repl-v0.20.0) - 2026-07-22

### Added
- implement ScyllaDB driver

### Fixed
- correct repl ctrl+c/cmd+c

### Other
- update file_type, i18n_inflector and postgresql_embedded
- update to Rust 1.97.1

## `rsql_core` - [0.20.0](https://github.com/theseus-rs/rsql/compare/rsql_core-v0.19.4...rsql_core-v0.20.0) - 2026-07-22

### Other
- update to Rust 1.97.1

## `rsql_formatters` - [0.20.0](https://github.com/theseus-rs/rsql/compare/rsql_formatters-v0.19.4...rsql_formatters-v0.20.0) - 2026-07-22

### Other
- update to Rust 1.97.1

## `rsql_drivers` - [0.20.0](https://github.com/theseus-rs/rsql/compare/rsql_drivers-v0.19.4...rsql_drivers-v0.20.0) - 2026-07-22

### Added
- implement ScyllaDB driver

### Fixed
- remove default tls config from dependant drivers

### Other
- update file_type, i18n_inflector and postgresql_embedded
- update to Rust 1.97.1

## `rsql_driver_zstd` - [0.20.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_zstd-v0.19.4...rsql_driver_zstd-v0.20.0) - 2026-07-22

### Other
- update to Rust 1.97.1

## `rsql_driver_yaml` - [0.20.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_yaml-v0.19.4...rsql_driver_yaml-v0.20.0) - 2026-07-22

### Other
- update to Rust 1.97.1

## `rsql_driver_xz` - [0.20.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_xz-v0.19.4...rsql_driver_xz-v0.20.0) - 2026-07-22

### Other
- update to Rust 1.97.1

## `rsql_driver_xml` - [0.20.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_xml-v0.19.4...rsql_driver_xml-v0.20.0) - 2026-07-22

### Other
- update to Rust 1.97.1

## `rsql_driver_tsv` - [0.20.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_tsv-v0.19.4...rsql_driver_tsv-v0.20.0) - 2026-07-22

### Other
- update to Rust 1.97.1

## `rsql_driver_sqlserver` - [0.20.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_sqlserver-v0.19.4...rsql_driver_sqlserver-v0.20.0) - 2026-07-22

### Other
- update to Rust 1.97.1

## `rsql_driver_snowflake` - [0.20.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_snowflake-v0.19.4...rsql_driver_snowflake-v0.20.0) - 2026-07-22

### Other
- update file_type, i18n_inflector and postgresql_embedded
- update to Rust 1.97.1

## `rsql_driver_s3` - [0.20.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_s3-v0.19.4...rsql_driver_s3-v0.20.0) - 2026-07-22

### Other
- update to Rust 1.97.1

## `rsql_driver_scylladb` - [0.20.0](https://github.com/theseus-rs/rsql/releases/tag/rsql_driver_scylladb-v0.20.0) - 2026-07-22

### Added
- implement ScyllaDB driver

## `rsql_driver_rusqlite` - [0.20.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_rusqlite-v0.19.4...rsql_driver_rusqlite-v0.20.0) - 2026-07-22

### Fixed
- remove default tls config from dependant drivers

### Other
- update to Rust 1.97.1

## `rsql_driver_sqlite` - [0.20.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_sqlite-v0.19.4...rsql_driver_sqlite-v0.20.0) - 2026-07-22

### Other
- update file_type, i18n_inflector and postgresql_embedded
- update to Rust 1.97.1
- update to sqlx=0.9.0

## `rsql_driver_redshift` - [0.20.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_redshift-v0.19.4...rsql_driver_redshift-v0.20.0) - 2026-07-22

### Fixed
- remove default tls config from dependant drivers

### Other
- update file_type, i18n_inflector and postgresql_embedded
- update to Rust 1.97.1

## `rsql_driver_postgres` - [0.20.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_postgres-v0.19.4...rsql_driver_postgres-v0.20.0) - 2026-07-22

### Fixed
- remove default tls config from dependant drivers

### Other
- update file_type, i18n_inflector and postgresql_embedded
- update to Rust 1.97.1

## `rsql_driver_parquet` - [0.20.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_parquet-v0.19.4...rsql_driver_parquet-v0.20.0) - 2026-07-22

### Other
- update to Rust 1.97.1

## `rsql_driver_orc` - [0.20.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_orc-v0.19.4...rsql_driver_orc-v0.20.0) - 2026-07-22

### Other
- update to Rust 1.97.1

## `rsql_driver_ods` - [0.20.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_ods-v0.19.4...rsql_driver_ods-v0.20.0) - 2026-07-22

### Other
- update to Rust 1.97.1

## `rsql_driver_mariadb` - [0.20.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_mariadb-v0.19.4...rsql_driver_mariadb-v0.20.0) - 2026-07-22

### Fixed
- remove default tls config from dependant drivers

### Other
- update file_type, i18n_inflector and postgresql_embedded
- update to Rust 1.97.1

## `rsql_driver_mysql` - [0.20.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_mysql-v0.19.4...rsql_driver_mysql-v0.20.0) - 2026-07-22

### Other
- update file_type, i18n_inflector and postgresql_embedded
- update to Rust 1.97.1
- update to sqlx=0.9.0

## `rsql_driver_lz4` - [0.20.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_lz4-v0.19.4...rsql_driver_lz4-v0.20.0) - 2026-07-22

### Other
- update to Rust 1.97.1

## `rsql_driver_libsql` - [0.20.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_libsql-v0.19.4...rsql_driver_libsql-v0.20.0) - 2026-07-22

### Other
- update to Rust 1.97.1

## `rsql_driver_jsonl` - [0.20.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_jsonl-v0.19.4...rsql_driver_jsonl-v0.20.0) - 2026-07-22

### Other
- update to Rust 1.97.1

## `rsql_driver_json` - [0.20.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_json-v0.19.4...rsql_driver_json-v0.20.0) - 2026-07-22

### Other
- update to Rust 1.97.1

## `rsql_driver_http` - [0.20.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_http-v0.19.4...rsql_driver_http-v0.20.0) - 2026-07-22

### Other
- update to Rust 1.97.1

## `rsql_driver_https` - [0.20.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_https-v0.19.4...rsql_driver_https-v0.20.0) - 2026-07-22

### Fixed
- remove default tls config from dependant drivers

### Other
- update file_type, i18n_inflector and postgresql_embedded
- update to Rust 1.97.1

## `rsql_driver_gzip` - [0.20.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_gzip-v0.19.4...rsql_driver_gzip-v0.20.0) - 2026-07-22

### Other
- update to Rust 1.97.1

## `rsql_driver_fwf` - [0.20.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_fwf-v0.19.4...rsql_driver_fwf-v0.20.0) - 2026-07-22

### Other
- update to Rust 1.97.1

## `rsql_driver_flightsql` - [0.20.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_flightsql-v0.19.4...rsql_driver_flightsql-v0.20.0) - 2026-07-22

### Other
- update to Rust 1.97.1

## `rsql_driver_file` - [0.20.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_file-v0.19.4...rsql_driver_file-v0.20.0) - 2026-07-22

### Other
- update to Rust 1.97.1

## `rsql_driver_excel` - [0.20.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_excel-v0.19.4...rsql_driver_excel-v0.20.0) - 2026-07-22

### Other
- update to Rust 1.97.1

## `rsql_driver_dynamodb` - [0.20.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_dynamodb-v0.19.4...rsql_driver_dynamodb-v0.20.0) - 2026-07-22

### Other
- update to Rust 1.97.1

## `rsql_driver_duckdb` - [0.20.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_duckdb-v0.19.4...rsql_driver_duckdb-v0.20.0) - 2026-07-22

### Other
- update to Rust 1.97.1

## `rsql_driver_cratedb` - [0.20.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_cratedb-v0.19.4...rsql_driver_cratedb-v0.20.0) - 2026-07-22

### Fixed
- remove default tls config from dependant drivers

### Other
- update file_type, i18n_inflector and postgresql_embedded
- update to Rust 1.97.1

## `rsql_driver_cockroachdb` - [0.20.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_cockroachdb-v0.19.4...rsql_driver_cockroachdb-v0.20.0) - 2026-07-22

### Fixed
- remove default tls config from dependant drivers

### Other
- update file_type, i18n_inflector and postgresql_embedded
- update to Rust 1.97.1

## `rsql_driver_postgresql` - [0.20.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_postgresql-v0.19.4...rsql_driver_postgresql-v0.20.0) - 2026-07-22

### Other
- update file_type, i18n_inflector and postgresql_embedded
- update to Rust 1.97.1
- update to sqlx=0.9.0

## `rsql_driver_clickhouse` - [0.20.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_clickhouse-v0.19.4...rsql_driver_clickhouse-v0.20.0) - 2026-07-22

### Other
- update to Rust 1.97.1

## `rsql_driver_bzip2` - [0.20.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_bzip2-v0.19.4...rsql_driver_bzip2-v0.20.0) - 2026-07-22

### Other
- update to Rust 1.97.1

## `rsql_driver_csv` - [0.20.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_csv-v0.19.4...rsql_driver_csv-v0.20.0) - 2026-07-22

### Other
- update to Rust 1.97.1

## `rsql_driver_delimited` - [0.20.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_delimited-v0.19.4...rsql_driver_delimited-v0.20.0) - 2026-07-22

### Other
- update to Rust 1.97.1

## `rsql_driver_brotli` - [0.20.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_brotli-v0.19.4...rsql_driver_brotli-v0.20.0) - 2026-07-22

### Other
- update to Rust 1.97.1

## `rsql_driver_avro` - [0.20.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_avro-v0.19.4...rsql_driver_avro-v0.20.0) - 2026-07-22

### Other
- update to Rust 1.97.1

## `rsql_driver_test_utils` - [0.20.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_test_utils-v0.19.4...rsql_driver_test_utils-v0.20.0) - 2026-07-22

### Other
- update to Rust 1.97.1

## `rsql_driver_arrow` - [0.20.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_arrow-v0.19.4...rsql_driver_arrow-v0.20.0) - 2026-07-22

### Other
- update to Rust 1.97.1

## `rsql_driver_polars` - [0.20.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_polars-v0.19.4...rsql_driver_polars-v0.20.0) - 2026-07-22

### Other
- update to Rust 1.97.1

## `rsql_driver` - [0.20.0](https://github.com/theseus-rs/rsql/compare/rsql_driver-v0.19.4...rsql_driver-v0.20.0) - 2026-07-22

### Other
- update file_type, i18n_inflector and postgresql_embedded
- update to Rust 1.97.1

## `rsql_cli` - [0.19.4](https://github.com/theseus-rs/rsql/compare/v0.19.3...v0.19.4) - 2026-05-18

### Added
- add additional language localization
- add views command
- update sqlserver driver url options

### Fixed
- update drivers to use bind variables for internal queries

### Other
- update dependencies
- update Cargo.toml dependencies
- update to rust 1.95.0
- update postgresql embedded version to 18.3.0
- replace serde-yaml with serde-saphyr

## `rsql_repl` - [0.19.4](https://github.com/theseus-rs/rsql/compare/rsql_repl-v0.19.3...rsql_repl-v0.19.4) - 2026-05-18

### Added
- add additional language localization
- add views command

### Other
- update dependencies

## `rsql_core` - [0.19.4](https://github.com/theseus-rs/rsql/compare/rsql_core-v0.19.3...rsql_core-v0.19.4) - 2026-05-18

### Other
- update dependencies

## `rsql_formatters` - [0.19.4](https://github.com/theseus-rs/rsql/compare/rsql_formatters-v0.19.3...rsql_formatters-v0.19.4) - 2026-05-18

### Added
- add additional language localization

### Other
- replace serde-yaml with serde-saphyr

## `rsql_drivers` - [0.19.4](https://github.com/theseus-rs/rsql/compare/rsql_drivers-v0.19.3...rsql_drivers-v0.19.4) - 2026-05-18

### Added
- add additional language localization
- add views command

## `rsql_driver_zstd` - [0.19.4](https://github.com/theseus-rs/rsql/compare/rsql_driver_zstd-v0.19.3...rsql_driver_zstd-v0.19.4) - 2026-05-18

### Other
- update Cargo.toml dependencies

## `rsql_driver_yaml` - [0.19.4](https://github.com/theseus-rs/rsql/compare/rsql_driver_yaml-v0.19.3...rsql_driver_yaml-v0.19.4) - 2026-05-18

### Other
- replace serde-yaml with serde-saphyr

## `rsql_driver_xz` - [0.19.4](https://github.com/theseus-rs/rsql/compare/rsql_driver_xz-v0.19.3...rsql_driver_xz-v0.19.4) - 2026-05-18

### Other
- update Cargo.toml dependencies

## `rsql_driver_xml` - [0.19.4](https://github.com/theseus-rs/rsql/compare/rsql_driver_xml-v0.19.3...rsql_driver_xml-v0.19.4) - 2026-05-18

### Other
- update Cargo.toml dependencies

## `rsql_driver_tsv` - [0.19.4](https://github.com/theseus-rs/rsql/compare/rsql_driver_tsv-v0.19.3...rsql_driver_tsv-v0.19.4) - 2026-05-18

### Other
- update Cargo.toml dependencies

## `rsql_driver_sqlserver` - [0.19.4](https://github.com/theseus-rs/rsql/compare/rsql_driver_sqlserver-v0.19.3...rsql_driver_sqlserver-v0.19.4) - 2026-05-18

### Added
- add views command
- update sqlserver driver url options

## `rsql_driver_snowflake` - [0.19.4](https://github.com/theseus-rs/rsql/compare/rsql_driver_snowflake-v0.19.3...rsql_driver_snowflake-v0.19.4) - 2026-05-18

### Other
- update Cargo.toml dependencies

## `rsql_driver_s3` - [0.19.4](https://github.com/theseus-rs/rsql/compare/rsql_driver_s3-v0.19.3...rsql_driver_s3-v0.19.4) - 2026-05-18

### Other
- update Cargo.toml dependencies

## `rsql_driver_rusqlite` - [0.19.4](https://github.com/theseus-rs/rsql/compare/rsql_driver_rusqlite-v0.19.3...rsql_driver_rusqlite-v0.19.4) - 2026-05-18

### Other
- update Cargo.toml dependencies

## `rsql_driver_sqlite` - [0.19.4](https://github.com/theseus-rs/rsql/compare/rsql_driver_sqlite-v0.19.3...rsql_driver_sqlite-v0.19.4) - 2026-05-18

### Added
- add views command

### Fixed
- update drivers to use bind variables for internal queries

## `rsql_driver_redshift` - [0.19.4](https://github.com/theseus-rs/rsql/compare/rsql_driver_redshift-v0.19.3...rsql_driver_redshift-v0.19.4) - 2026-05-18

### Other
- update Cargo.toml dependencies

## `rsql_driver_postgres` - [0.19.4](https://github.com/theseus-rs/rsql/compare/rsql_driver_postgres-v0.19.3...rsql_driver_postgres-v0.19.4) - 2026-05-18

### Other
- update postgresql embedded version to 18.3.0

## `rsql_driver_parquet` - [0.19.4](https://github.com/theseus-rs/rsql/compare/rsql_driver_parquet-v0.19.3...rsql_driver_parquet-v0.19.4) - 2026-05-18

### Other
- update Cargo.toml dependencies

## `rsql_driver_orc` - [0.19.4](https://github.com/theseus-rs/rsql/compare/rsql_driver_orc-v0.19.3...rsql_driver_orc-v0.19.4) - 2026-05-18

### Other
- update Cargo.toml dependencies

## `rsql_driver_ods` - [0.19.4](https://github.com/theseus-rs/rsql/compare/rsql_driver_ods-v0.19.3...rsql_driver_ods-v0.19.4) - 2026-05-18

### Other
- update Cargo.toml dependencies

## `rsql_driver_mariadb` - [0.19.4](https://github.com/theseus-rs/rsql/compare/rsql_driver_mariadb-v0.19.3...rsql_driver_mariadb-v0.19.4) - 2026-05-18

### Other
- update Cargo.toml dependencies

## `rsql_driver_mysql` - [0.19.4](https://github.com/theseus-rs/rsql/compare/rsql_driver_mysql-v0.19.3...rsql_driver_mysql-v0.19.4) - 2026-05-18

### Added
- add views command

## `rsql_driver_lz4` - [0.19.4](https://github.com/theseus-rs/rsql/compare/rsql_driver_lz4-v0.19.3...rsql_driver_lz4-v0.19.4) - 2026-05-18

### Other
- update Cargo.toml dependencies

## `rsql_driver_libsql` - [0.19.4](https://github.com/theseus-rs/rsql/compare/rsql_driver_libsql-v0.19.3...rsql_driver_libsql-v0.19.4) - 2026-05-18

### Added
- add views command

### Fixed
- update drivers to use bind variables for internal queries

## `rsql_driver_jsonl` - [0.19.4](https://github.com/theseus-rs/rsql/compare/rsql_driver_jsonl-v0.19.3...rsql_driver_jsonl-v0.19.4) - 2026-05-18

### Other
- update Cargo.toml dependencies

## `rsql_driver_json` - [0.19.4](https://github.com/theseus-rs/rsql/compare/rsql_driver_json-v0.19.3...rsql_driver_json-v0.19.4) - 2026-05-18

### Other
- update Cargo.toml dependencies

## `rsql_driver_http` - [0.19.4](https://github.com/theseus-rs/rsql/compare/rsql_driver_http-v0.19.3...rsql_driver_http-v0.19.4) - 2026-05-18

### Other
- update to rust 1.95.0

## `rsql_driver_https` - [0.19.4](https://github.com/theseus-rs/rsql/compare/rsql_driver_https-v0.19.3...rsql_driver_https-v0.19.4) - 2026-05-18

### Fixed
- update drivers to use bind variables for internal queries

### Other
- update to rust 1.95.0

## `rsql_driver_gzip` - [0.19.4](https://github.com/theseus-rs/rsql/compare/rsql_driver_gzip-v0.19.3...rsql_driver_gzip-v0.19.4) - 2026-05-18

### Other
- update Cargo.toml dependencies

## `rsql_driver_fwf` - [0.19.4](https://github.com/theseus-rs/rsql/compare/rsql_driver_fwf-v0.19.3...rsql_driver_fwf-v0.19.4) - 2026-05-18

### Other
- update Cargo.toml dependencies

## `rsql_driver_flightsql` - [0.19.4](https://github.com/theseus-rs/rsql/compare/rsql_driver_flightsql-v0.19.3...rsql_driver_flightsql-v0.19.4) - 2026-05-18

### Other
- update Cargo.toml dependencies

## `rsql_driver_file` - [0.19.4](https://github.com/theseus-rs/rsql/compare/rsql_driver_file-v0.19.3...rsql_driver_file-v0.19.4) - 2026-05-18

### Other
- update Cargo.toml dependencies

## `rsql_driver_excel` - [0.19.4](https://github.com/theseus-rs/rsql/compare/rsql_driver_excel-v0.19.3...rsql_driver_excel-v0.19.4) - 2026-05-18

### Other
- update Cargo.toml dependencies

## `rsql_driver_dynamodb` - [0.19.4](https://github.com/theseus-rs/rsql/compare/rsql_driver_dynamodb-v0.19.3...rsql_driver_dynamodb-v0.19.4) - 2026-05-18

### Other
- update Cargo.toml dependencies

## `rsql_driver_duckdb` - [0.19.4](https://github.com/theseus-rs/rsql/compare/rsql_driver_duckdb-v0.19.3...rsql_driver_duckdb-v0.19.4) - 2026-05-18

### Added
- add views command

## `rsql_driver_cratedb` - [0.19.4](https://github.com/theseus-rs/rsql/compare/rsql_driver_cratedb-v0.19.3...rsql_driver_cratedb-v0.19.4) - 2026-05-18

### Other
- update Cargo.toml dependencies

## `rsql_driver_cockroachdb` - [0.19.4](https://github.com/theseus-rs/rsql/compare/rsql_driver_cockroachdb-v0.19.3...rsql_driver_cockroachdb-v0.19.4) - 2026-05-18

### Other
- update Cargo.toml dependencies

## `rsql_driver_postgresql` - [0.19.4](https://github.com/theseus-rs/rsql/compare/rsql_driver_postgresql-v0.19.3...rsql_driver_postgresql-v0.19.4) - 2026-05-18

### Added
- add views command

### Other
- update postgresql embedded version to 18.3.0

## `rsql_driver_clickhouse` - [0.19.4](https://github.com/theseus-rs/rsql/compare/rsql_driver_clickhouse-v0.19.3...rsql_driver_clickhouse-v0.19.4) - 2026-05-18

### Added
- add views command

### Fixed
- update drivers to use bind variables for internal queries

## `rsql_driver_bzip2` - [0.19.4](https://github.com/theseus-rs/rsql/compare/rsql_driver_bzip2-v0.19.3...rsql_driver_bzip2-v0.19.4) - 2026-05-18

### Other
- update Cargo.toml dependencies

## `rsql_driver_csv` - [0.19.4](https://github.com/theseus-rs/rsql/compare/rsql_driver_csv-v0.19.3...rsql_driver_csv-v0.19.4) - 2026-05-18

### Other
- update Cargo.toml dependencies

## `rsql_driver_delimited` - [0.19.4](https://github.com/theseus-rs/rsql/compare/rsql_driver_delimited-v0.19.3...rsql_driver_delimited-v0.19.4) - 2026-05-18

### Other
- update Cargo.toml dependencies

## `rsql_driver_brotli` - [0.19.4](https://github.com/theseus-rs/rsql/compare/rsql_driver_brotli-v0.19.3...rsql_driver_brotli-v0.19.4) - 2026-05-18

### Other
- update Cargo.toml dependencies

## `rsql_driver_avro` - [0.19.4](https://github.com/theseus-rs/rsql/compare/rsql_driver_avro-v0.19.3...rsql_driver_avro-v0.19.4) - 2026-05-18

### Other
- update Cargo.toml dependencies

## `rsql_driver_arrow` - [0.19.4](https://github.com/theseus-rs/rsql/compare/rsql_driver_arrow-v0.19.3...rsql_driver_arrow-v0.19.4) - 2026-05-18

### Other
- update Cargo.toml dependencies

## `rsql_driver_polars` - [0.19.4](https://github.com/theseus-rs/rsql/compare/rsql_driver_polars-v0.19.3...rsql_driver_polars-v0.19.4) - 2026-05-18

### Fixed
- update drivers to use bind variables for internal queries

## `rsql_driver` - [0.19.4](https://github.com/theseus-rs/rsql/compare/rsql_driver-v0.19.3...rsql_driver-v0.19.4) - 2026-05-18

### Added
- add additional language localization
- add views command

## `rsql_cli` - [0.19.3](https://github.com/theseus-rs/rsql/compare/v0.19.2...v0.19.3) - 2025-09-02

### Added
- implement primary and foreign key constraint support

### Other
- update default postgresql embedded version to 18.2.0
- update postgres driver to use jiff instead of chrono
- update to rust 1.92.0
- update demos

## `rsql_cli` - [0.19.2](https://github.com/theseus-rs/rsql/compare/v0.19.1...v0.19.2) - 2025-09-01

### Added
- add clickhouse driver

### Other
- update Cargo.toml dependencies
- correct clippy lints
- update dependencies
- improve footer time formatting

## `rsql_repl` - [0.19.2](https://github.com/theseus-rs/rsql/compare/rsql_repl-v0.19.1...rsql_repl-v0.19.2) - 2025-09-01

### Added
- add clickhouse driver

### Other
- correct clippy lints

## `rsql_core` - [0.19.2](https://github.com/theseus-rs/rsql/compare/rsql_core-v0.19.1...rsql_core-v0.19.2) - 2025-09-01

### Other
- update Cargo.toml dependencies

## `rsql_formatters` - [0.19.2](https://github.com/theseus-rs/rsql/compare/rsql_formatters-v0.19.1...rsql_formatters-v0.19.2) - 2025-09-01

### Other
- improve footer time formatting

## `rsql_drivers` - [0.19.2](https://github.com/theseus-rs/rsql/compare/rsql_drivers-v0.19.1...rsql_drivers-v0.19.2) - 2025-09-01

### Added
- add clickhouse driver

## `rsql_driver_zstd` - [0.19.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_zstd-v0.19.1...rsql_driver_zstd-v0.19.2) - 2025-09-01

### Other
- correct clippy lints

## `rsql_driver_yaml` - [0.19.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_yaml-v0.19.1...rsql_driver_yaml-v0.19.2) - 2025-09-01

### Other
- update Cargo.toml dependencies

## `rsql_driver_xz` - [0.19.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_xz-v0.19.1...rsql_driver_xz-v0.19.2) - 2025-09-01

### Other
- correct clippy lints

## `rsql_driver_xml` - [0.19.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_xml-v0.19.1...rsql_driver_xml-v0.19.2) - 2025-09-01

### Other
- update dependencies

## `rsql_driver_tsv` - [0.19.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_tsv-v0.19.1...rsql_driver_tsv-v0.19.2) - 2025-09-01

### Other
- update Cargo.toml dependencies

## `rsql_driver_sqlserver` - [0.19.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_sqlserver-v0.19.1...rsql_driver_sqlserver-v0.19.2) - 2025-09-01

### Other
- correct clippy lints

## `rsql_driver_snowflake` - [0.19.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_snowflake-v0.19.1...rsql_driver_snowflake-v0.19.2) - 2025-09-01

### Other
- update Cargo.toml dependencies

## `rsql_driver_s3` - [0.19.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_s3-v0.19.1...rsql_driver_s3-v0.19.2) - 2025-09-01

### Other
- correct clippy lints

## `rsql_driver_rusqlite` - [0.19.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_rusqlite-v0.19.1...rsql_driver_rusqlite-v0.19.2) - 2025-09-01

### Other
- correct clippy lints

## `rsql_driver_sqlite` - [0.19.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_sqlite-v0.19.1...rsql_driver_sqlite-v0.19.2) - 2025-09-01

### Other
- correct clippy lints

## `rsql_driver_redshift` - [0.19.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_redshift-v0.19.1...rsql_driver_redshift-v0.19.2) - 2025-09-01

### Other
- update Cargo.toml dependencies

## `rsql_driver_postgres` - [0.19.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_postgres-v0.19.1...rsql_driver_postgres-v0.19.2) - 2025-09-01

### Other
- correct clippy lints

## `rsql_driver_parquet` - [0.19.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_parquet-v0.19.1...rsql_driver_parquet-v0.19.2) - 2025-09-01

### Other
- update Cargo.toml dependencies

## `rsql_driver_orc` - [0.19.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_orc-v0.19.1...rsql_driver_orc-v0.19.2) - 2025-09-01

### Other
- update Cargo.toml dependencies

## `rsql_driver_ods` - [0.19.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_ods-v0.19.1...rsql_driver_ods-v0.19.2) - 2025-09-01

### Other
- update Cargo.toml dependencies

## `rsql_driver_mariadb` - [0.19.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_mariadb-v0.19.1...rsql_driver_mariadb-v0.19.2) - 2025-09-01

### Other
- update Cargo.toml dependencies

## `rsql_driver_mysql` - [0.19.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_mysql-v0.19.1...rsql_driver_mysql-v0.19.2) - 2025-09-01

### Other
- correct clippy lints

## `rsql_driver_lz4` - [0.19.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_lz4-v0.19.1...rsql_driver_lz4-v0.19.2) - 2025-09-01

### Other
- correct clippy lints

## `rsql_driver_libsql` - [0.19.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_libsql-v0.19.1...rsql_driver_libsql-v0.19.2) - 2025-09-01

### Other
- update dependencies
- correct clippy lints

## `rsql_driver_jsonl` - [0.19.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_jsonl-v0.19.1...rsql_driver_jsonl-v0.19.2) - 2025-09-01

### Other
- update Cargo.toml dependencies

## `rsql_driver_json` - [0.19.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_json-v0.19.1...rsql_driver_json-v0.19.2) - 2025-09-01

### Other
- update Cargo.toml dependencies

## `rsql_driver_http` - [0.19.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_http-v0.19.1...rsql_driver_http-v0.19.2) - 2025-09-01

### Other
- update Cargo.toml dependencies

## `rsql_driver_https` - [0.19.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_https-v0.19.1...rsql_driver_https-v0.19.2) - 2025-09-01

### Other
- correct clippy lints

## `rsql_driver_gzip` - [0.19.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_gzip-v0.19.1...rsql_driver_gzip-v0.19.2) - 2025-09-01

### Other
- correct clippy lints

## `rsql_driver_fwf` - [0.19.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_fwf-v0.19.1...rsql_driver_fwf-v0.19.2) - 2025-09-01

### Other
- update Cargo.toml dependencies

## `rsql_driver_flightsql` - [0.19.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_flightsql-v0.19.1...rsql_driver_flightsql-v0.19.2) - 2025-09-01

### Other
- update Cargo.toml dependencies

## `rsql_driver_file` - [0.19.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_file-v0.19.1...rsql_driver_file-v0.19.2) - 2025-09-01

### Other
- update Cargo.toml dependencies

## `rsql_driver_excel` - [0.19.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_excel-v0.19.1...rsql_driver_excel-v0.19.2) - 2025-09-01

### Other
- update Cargo.toml dependencies

## `rsql_driver_dynamodb` - [0.19.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_dynamodb-v0.19.1...rsql_driver_dynamodb-v0.19.2) - 2025-09-01

### Other
- update Cargo.toml dependencies

## `rsql_driver_duckdb` - [0.19.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_duckdb-v0.19.1...rsql_driver_duckdb-v0.19.2) - 2025-09-01

### Other
- correct clippy lints

## `rsql_driver_clickhouse` - [0.19.2](https://github.com/theseus-rs/rsql/releases/tag/rsql_driver_clickhouse-v0.19.2) - 2025-09-01

### Added
- add clickhouse driver

### Other
- rsql-v0.19.2

## `rsql_driver_cratedb` - [0.19.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_cratedb-v0.19.1...rsql_driver_cratedb-v0.19.2) - 2025-09-01

### Other
- update Cargo.toml dependencies

## `rsql_driver_cockroachdb` - [0.19.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_cockroachdb-v0.19.1...rsql_driver_cockroachdb-v0.19.2) - 2025-09-01

### Other
- update Cargo.toml dependencies

## `rsql_driver_postgresql` - [0.19.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_postgresql-v0.19.1...rsql_driver_postgresql-v0.19.2) - 2025-09-01

### Other
- correct clippy lints

## `rsql_driver_clickhouse` - [0.19.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_clickhouse-v0.19.1...rsql_driver_clickhouse-v0.19.2) - 2025-09-01

### Added
- add clickhouse driver

## `rsql_driver_bzip2` - [0.19.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_bzip2-v0.19.1...rsql_driver_bzip2-v0.19.2) - 2025-09-01

### Other
- update dependencies
- correct clippy lints

## `rsql_driver_csv` - [0.19.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_csv-v0.19.1...rsql_driver_csv-v0.19.2) - 2025-09-01

### Other
- update Cargo.toml dependencies

## `rsql_driver_delimited` - [0.19.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_delimited-v0.19.1...rsql_driver_delimited-v0.19.2) - 2025-09-01

### Other
- update Cargo.toml dependencies

## `rsql_driver_brotli` - [0.19.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_brotli-v0.19.1...rsql_driver_brotli-v0.19.2) - 2025-09-01

### Other
- correct clippy lints

## `rsql_driver_avro` - [0.19.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_avro-v0.19.1...rsql_driver_avro-v0.19.2) - 2025-09-01

### Other
- update Cargo.toml dependencies

## `rsql_driver_arrow` - [0.19.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_arrow-v0.19.1...rsql_driver_arrow-v0.19.2) - 2025-09-01

### Other
- update Cargo.toml dependencies

## `rsql_driver_polars` - [0.19.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_polars-v0.19.1...rsql_driver_polars-v0.19.2) - 2025-09-01

### Other
- update Cargo.toml dependencies

## `rsql_driver` - [0.19.2](https://github.com/theseus-rs/rsql/compare/rsql_driver-v0.19.1...rsql_driver-v0.19.2) - 2025-09-01

### Other
- update Cargo.toml dependencies

## `rsql_cli` - [0.19.1](https://github.com/theseus-rs/rsql/compare/v0.19.0...v0.19.1) - 2025-07-10

### Fixed
- correct url.to_file() logic to return path even if file does not exist
- add support for mysql bigint unsigned

### Other
- update linux build configuration
- add documentation for Homebrew
- minor documentation updates
- update the online documentation
- fix 'system' command demo
- clean up completer, add convenience function for current schema

## `rsql_repl` - [0.19.1](https://github.com/theseus-rs/rsql/compare/rsql_repl-v0.19.0...rsql_repl-v0.19.1) - 2025-07-10

### Other
- clean up completer, add convenience function for current schema

## `rsql_driver_mysql` - [0.19.1](https://github.com/theseus-rs/rsql/compare/rsql_driver_mysql-v0.19.0...rsql_driver_mysql-v0.19.1) - 2025-07-10

### Fixed
- add support for mysql bigint unsigned

## `rsql_driver` - [0.19.1](https://github.com/theseus-rs/rsql/compare/rsql_driver-v0.19.0...rsql_driver-v0.19.1) - 2025-07-10

### Fixed
- correct url.to_file() logic to return path even if file does not exist

### Other
- clean up completer, add convenience function for current schema

## `rsql_driver_cratedb` - [0.19.0](https://github.com/theseus-rs/rsql/releases/tag/rsql_driver_cratedb-v0.19.0) - 2025-05-29

### Added
- add cratedb driver

## `rsql_driver_flightsql` - [0.19.0](https://github.com/theseus-rs/rsql/releases/tag/rsql_driver_flightsql-v0.19.0) - 2025-05-29

### Added
- add flightsql driver

## `rsql_cli` - [0.19.0](https://github.com/theseus-rs/rsql/compare/v0.18.3...v0.19.0) - 2025-05-29

### Added
- add cratedb driver
- add flightsql driver
- [**breaking**] add metadata catalog support

### Other
- update to aws-config=1.6.3, aws-lc-rs=1.131., aws-swd-dynamodb=1.78.0, aws-sdk-s3=1.89.0, clap=4.5.39,
  criterion=0.6.0, jiff=0.2.14, libsql=0.9.8, postgresql_embedded=0.18.5, reqwest=0.12.18, rust-i18n=3.1.5,
  rustyline=16.0.0, tokio=1.45.1, uuid=1.17.0
- convert all demos to use vhs
- update Cargo.toml dependencies

## `rsql_repl` - [0.19.0](https://github.com/theseus-rs/rsql/compare/rsql_repl-v0.18.3...rsql_repl-v0.19.0) - 2025-05-29

### Added
- add cratedb driver

## `rsql_core` - [0.19.0](https://github.com/theseus-rs/rsql/compare/rsql_core-v0.18.3...rsql_core-v0.19.0) - 2025-05-29

### Other
- update Cargo.toml dependencies

## `rsql_formatters` - [0.19.0](https://github.com/theseus-rs/rsql/compare/rsql_formatters-v0.18.3...rsql_formatters-v0.19.0) - 2025-05-29

### Other
- update Cargo.toml dependencies

## `rsql_drivers` - [0.19.0](https://github.com/theseus-rs/rsql/compare/rsql_drivers-v0.18.3...rsql_drivers-v0.19.0) - 2025-05-29

### Added
- add cratedb driver

## `rsql_driver_zstd` - [0.19.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_zstd-v0.18.3...rsql_driver_zstd-v0.19.0) - 2025-05-29

### Other
- update Cargo.toml dependencies

## `rsql_driver_yaml` - [0.19.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_yaml-v0.18.3...rsql_driver_yaml-v0.19.0) - 2025-05-29

### Other
- update Cargo.toml dependencies

## `rsql_driver_xz` - [0.19.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_xz-v0.18.3...rsql_driver_xz-v0.19.0) - 2025-05-29

### Other
- update Cargo.toml dependencies

## `rsql_driver_xml` - [0.19.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_xml-v0.18.3...rsql_driver_xml-v0.19.0) - 2025-05-29

### Other
- update Cargo.toml dependencies

## `rsql_driver_tsv` - [0.19.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_tsv-v0.18.3...rsql_driver_tsv-v0.19.0) - 2025-05-29

### Other
- update Cargo.toml dependencies

## `rsql_driver_sqlserver` - [0.19.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_sqlserver-v0.18.3...rsql_driver_sqlserver-v0.19.0) - 2025-05-29

### Other
- update Cargo.toml dependencies

## `rsql_driver_snowflake` - [0.19.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_snowflake-v0.18.3...rsql_driver_snowflake-v0.19.0) - 2025-05-29

### Other
- update Cargo.toml dependencies

## `rsql_driver_s3` - [0.19.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_s3-v0.18.3...rsql_driver_s3-v0.19.0) - 2025-05-29

### Other
- update Cargo.toml dependencies

## `rsql_driver_rusqlite` - [0.19.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_rusqlite-v0.18.3...rsql_driver_rusqlite-v0.19.0) - 2025-05-29

### Other
- update Cargo.toml dependencies

## `rsql_driver_sqlite` - [0.19.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_sqlite-v0.18.3...rsql_driver_sqlite-v0.19.0) - 2025-05-29

### Other
- update Cargo.toml dependencies

## `rsql_driver_redshift` - [0.19.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_redshift-v0.18.3...rsql_driver_redshift-v0.19.0) - 2025-05-29

### Other
- update Cargo.toml dependencies

## `rsql_driver_postgres` - [0.19.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_postgres-v0.18.3...rsql_driver_postgres-v0.19.0) - 2025-05-29

### Other
- update Cargo.toml dependencies

## `rsql_driver_parquet` - [0.19.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_parquet-v0.18.3...rsql_driver_parquet-v0.19.0) - 2025-05-29

### Other
- update Cargo.toml dependencies

## `rsql_driver_orc` - [0.19.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_orc-v0.18.3...rsql_driver_orc-v0.19.0) - 2025-05-29

### Other
- update Cargo.toml dependencies

## `rsql_driver_ods` - [0.19.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_ods-v0.18.3...rsql_driver_ods-v0.19.0) - 2025-05-29

### Other
- update Cargo.toml dependencies

## `rsql_driver_mariadb` - [0.19.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_mariadb-v0.18.3...rsql_driver_mariadb-v0.19.0) - 2025-05-29

### Other
- update Cargo.toml dependencies

## `rsql_driver_mysql` - [0.19.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_mysql-v0.18.3...rsql_driver_mysql-v0.19.0) - 2025-05-29

### Other
- update Cargo.toml dependencies

## `rsql_driver_lz4` - [0.19.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_lz4-v0.18.3...rsql_driver_lz4-v0.19.0) - 2025-05-29

### Other
- update Cargo.toml dependencies

## `rsql_driver_libsql` - [0.19.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_libsql-v0.18.3...rsql_driver_libsql-v0.19.0) - 2025-05-29

### Other
- update Cargo.toml dependencies

## `rsql_driver_jsonl` - [0.19.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_jsonl-v0.18.3...rsql_driver_jsonl-v0.19.0) - 2025-05-29

### Other
- update Cargo.toml dependencies

## `rsql_driver_json` - [0.19.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_json-v0.18.3...rsql_driver_json-v0.19.0) - 2025-05-29

### Other
- update Cargo.toml dependencies

## `rsql_driver_http` - [0.19.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_http-v0.18.3...rsql_driver_http-v0.19.0) - 2025-05-29

### Other
- update Cargo.toml dependencies

## `rsql_driver_https` - [0.19.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_https-v0.18.3...rsql_driver_https-v0.19.0) - 2025-05-29

### Other
- update Cargo.toml dependencies

## `rsql_driver_gzip` - [0.19.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_gzip-v0.18.3...rsql_driver_gzip-v0.19.0) - 2025-05-29

### Other
- update Cargo.toml dependencies

## `rsql_driver_fwf` - [0.19.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_fwf-v0.18.3...rsql_driver_fwf-v0.19.0) - 2025-05-29

### Other
- update Cargo.toml dependencies

## `rsql_driver_file` - [0.19.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_file-v0.18.3...rsql_driver_file-v0.19.0) - 2025-05-29

### Other
- update Cargo.toml dependencies

## `rsql_driver_excel` - [0.19.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_excel-v0.18.3...rsql_driver_excel-v0.19.0) - 2025-05-29

### Other
- update Cargo.toml dependencies

## `rsql_driver_dynamodb` - [0.19.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_dynamodb-v0.18.3...rsql_driver_dynamodb-v0.19.0) - 2025-05-29

### Other
- update Cargo.toml dependencies

## `rsql_driver_duckdb` - [0.19.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_duckdb-v0.18.3...rsql_driver_duckdb-v0.19.0) - 2025-05-29

### Other
- update Cargo.toml dependencies

## `rsql_driver_cratedb` - [0.19.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_cratedb-v0.18.3...rsql_driver_cratedb-v0.19.0) - 2025-05-29

### Added
- add cratedb driver

## `rsql_driver_cockroachdb` - [0.19.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_cockroachdb-v0.18.3...rsql_driver_cockroachdb-v0.19.0) - 2025-05-29

### Other
- update Cargo.toml dependencies

## `rsql_driver_postgresql` - [0.19.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_postgresql-v0.18.3...rsql_driver_postgresql-v0.19.0) - 2025-05-29

### Other
- update Cargo.toml dependencies

## `rsql_driver_bzip2` - [0.19.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_bzip2-v0.18.3...rsql_driver_bzip2-v0.19.0) - 2025-05-29

### Other
- update Cargo.toml dependencies

## `rsql_driver_csv` - [0.19.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_csv-v0.18.3...rsql_driver_csv-v0.19.0) - 2025-05-29

### Other
- update Cargo.toml dependencies

## `rsql_driver_delimited` - [0.19.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_delimited-v0.18.3...rsql_driver_delimited-v0.19.0) - 2025-05-29

### Other
- update Cargo.toml dependencies

## `rsql_driver_brotli` - [0.19.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_brotli-v0.18.3...rsql_driver_brotli-v0.19.0) - 2025-05-29

### Other
- update Cargo.toml dependencies

## `rsql_driver_avro` - [0.19.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_avro-v0.18.3...rsql_driver_avro-v0.19.0) - 2025-05-29

### Other
- update Cargo.toml dependencies

## `rsql_driver_arrow` - [0.19.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_arrow-v0.18.3...rsql_driver_arrow-v0.19.0) - 2025-05-29

### Other
- update Cargo.toml dependencies

## `rsql_driver_polars` - [0.19.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_polars-v0.18.3...rsql_driver_polars-v0.19.0) - 2025-05-29

### Other
- update Cargo.toml dependencies

## `rsql_driver` - [0.19.0](https://github.com/theseus-rs/rsql/compare/rsql_driver-v0.18.3...rsql_driver-v0.19.0) - 2025-05-29

### Other
- update Cargo.toml dependencies

## `rsql_cli` - [0.18.3](https://github.com/theseus-rs/rsql/compare/v0.18.2...v0.18.3) - 2025-05-16

### Other
- update to Rust 1.87.0
- update Cargo.toml dependencies

## `rsql_core` - [0.18.3](https://github.com/theseus-rs/rsql/compare/rsql_core-v0.18.2...rsql_core-v0.18.3) - 2025-05-16

### Other
- update to Rust 1.87.0
- update Cargo.toml dependencies

## `rsql_formatters` - [0.18.3](https://github.com/theseus-rs/rsql/compare/rsql_formatters-v0.18.2...rsql_formatters-v0.18.3) - 2025-05-16

### Other
- update to Rust 1.87.0
- update Cargo.toml dependencies

## `rsql_drivers` - [0.18.3](https://github.com/theseus-rs/rsql/compare/rsql_drivers-v0.18.2...rsql_drivers-v0.18.3) - 2025-05-16

### Other
- update to Rust 1.87.0
- update Cargo.toml dependencies

## `rsql_driver_zstd` - [0.18.3](https://github.com/theseus-rs/rsql/compare/rsql_driver_zstd-v0.18.2...rsql_driver_zstd-v0.18.3) - 2025-05-16

### Other
- update to Rust 1.87.0
- update Cargo.toml dependencies

## `rsql_driver_yaml` - [0.18.3](https://github.com/theseus-rs/rsql/compare/rsql_driver_yaml-v0.18.2...rsql_driver_yaml-v0.18.3) - 2025-05-16

### Other
- update to Rust 1.87.0
- update Cargo.toml dependencies

## `rsql_driver_xz` - [0.18.3](https://github.com/theseus-rs/rsql/compare/rsql_driver_xz-v0.18.2...rsql_driver_xz-v0.18.3) - 2025-05-16

### Other
- update to Rust 1.87.0
- update Cargo.toml dependencies

## `rsql_driver_xml` - [0.18.3](https://github.com/theseus-rs/rsql/compare/rsql_driver_xml-v0.18.2...rsql_driver_xml-v0.18.3) - 2025-05-16

### Other
- update to Rust 1.87.0
- update Cargo.toml dependencies

## `rsql_driver_tsv` - [0.18.3](https://github.com/theseus-rs/rsql/compare/rsql_driver_tsv-v0.18.2...rsql_driver_tsv-v0.18.3) - 2025-05-16

### Other
- update to Rust 1.87.0
- update Cargo.toml dependencies

## `rsql_driver_sqlserver` - [0.18.3](https://github.com/theseus-rs/rsql/compare/rsql_driver_sqlserver-v0.18.2...rsql_driver_sqlserver-v0.18.3) - 2025-05-16

### Other
- update to Rust 1.87.0
- update Cargo.toml dependencies

## `rsql_driver_snowflake` - [0.18.3](https://github.com/theseus-rs/rsql/compare/rsql_driver_snowflake-v0.18.2...rsql_driver_snowflake-v0.18.3) - 2025-05-16

### Other
- update to Rust 1.87.0
- update Cargo.toml dependencies

## `rsql_driver_s3` - [0.18.3](https://github.com/theseus-rs/rsql/compare/rsql_driver_s3-v0.18.2...rsql_driver_s3-v0.18.3) - 2025-05-16

### Other
- update to Rust 1.87.0
- update Cargo.toml dependencies

## `rsql_driver_rusqlite` - [0.18.3](https://github.com/theseus-rs/rsql/compare/rsql_driver_rusqlite-v0.18.2...rsql_driver_rusqlite-v0.18.3) - 2025-05-16

### Other
- update to Rust 1.87.0
- update Cargo.toml dependencies

## `rsql_driver_sqlite` - [0.18.3](https://github.com/theseus-rs/rsql/compare/rsql_driver_sqlite-v0.18.2...rsql_driver_sqlite-v0.18.3) - 2025-05-16

### Other
- update to Rust 1.87.0
- update Cargo.toml dependencies

## `rsql_driver_redshift` - [0.18.3](https://github.com/theseus-rs/rsql/compare/rsql_driver_redshift-v0.18.2...rsql_driver_redshift-v0.18.3) - 2025-05-16

### Other
- update to Rust 1.87.0
- update Cargo.toml dependencies

## `rsql_driver_postgres` - [0.18.3](https://github.com/theseus-rs/rsql/compare/rsql_driver_postgres-v0.18.2...rsql_driver_postgres-v0.18.3) - 2025-05-16

### Other
- update to Rust 1.87.0
- update Cargo.toml dependencies

## `rsql_driver_parquet` - [0.18.3](https://github.com/theseus-rs/rsql/compare/rsql_driver_parquet-v0.18.2...rsql_driver_parquet-v0.18.3) - 2025-05-16

### Other
- update to Rust 1.87.0
- update Cargo.toml dependencies

## `rsql_driver_orc` - [0.18.3](https://github.com/theseus-rs/rsql/compare/rsql_driver_orc-v0.18.2...rsql_driver_orc-v0.18.3) - 2025-05-16

### Other
- update to Rust 1.87.0
- update Cargo.toml dependencies

## `rsql_driver_ods` - [0.18.3](https://github.com/theseus-rs/rsql/compare/rsql_driver_ods-v0.18.2...rsql_driver_ods-v0.18.3) - 2025-05-16

### Other
- update to Rust 1.87.0
- update Cargo.toml dependencies

## `rsql_driver_mariadb` - [0.18.3](https://github.com/theseus-rs/rsql/compare/rsql_driver_mariadb-v0.18.2...rsql_driver_mariadb-v0.18.3) - 2025-05-16

### Other
- update to Rust 1.87.0
- update Cargo.toml dependencies

## `rsql_driver_mysql` - [0.18.3](https://github.com/theseus-rs/rsql/compare/rsql_driver_mysql-v0.18.2...rsql_driver_mysql-v0.18.3) - 2025-05-16

### Other
- update to Rust 1.87.0
- update Cargo.toml dependencies

## `rsql_driver_lz4` - [0.18.3](https://github.com/theseus-rs/rsql/compare/rsql_driver_lz4-v0.18.2...rsql_driver_lz4-v0.18.3) - 2025-05-16

### Other
- update to Rust 1.87.0
- update Cargo.toml dependencies

## `rsql_driver_libsql` - [0.18.3](https://github.com/theseus-rs/rsql/compare/rsql_driver_libsql-v0.18.2...rsql_driver_libsql-v0.18.3) - 2025-05-16

### Other
- update to Rust 1.87.0
- update Cargo.toml dependencies

## `rsql_driver_jsonl` - [0.18.3](https://github.com/theseus-rs/rsql/compare/rsql_driver_jsonl-v0.18.2...rsql_driver_jsonl-v0.18.3) - 2025-05-16

### Other
- update to Rust 1.87.0
- update Cargo.toml dependencies

## `rsql_driver_json` - [0.18.3](https://github.com/theseus-rs/rsql/compare/rsql_driver_json-v0.18.2...rsql_driver_json-v0.18.3) - 2025-05-16

### Other
- update to Rust 1.87.0
- update Cargo.toml dependencies

## `rsql_driver_http` - [0.18.3](https://github.com/theseus-rs/rsql/compare/rsql_driver_http-v0.18.2...rsql_driver_http-v0.18.3) - 2025-05-16

### Other
- update to Rust 1.87.0
- update Cargo.toml dependencies

## `rsql_driver_https` - [0.18.3](https://github.com/theseus-rs/rsql/compare/rsql_driver_https-v0.18.2...rsql_driver_https-v0.18.3) - 2025-05-16

### Other
- update to Rust 1.87.0
- update Cargo.toml dependencies

## `rsql_driver_gzip` - [0.18.3](https://github.com/theseus-rs/rsql/compare/rsql_driver_gzip-v0.18.2...rsql_driver_gzip-v0.18.3) - 2025-05-16

### Other
- update to Rust 1.87.0
- update Cargo.toml dependencies

## `rsql_driver_fwf` - [0.18.3](https://github.com/theseus-rs/rsql/compare/rsql_driver_fwf-v0.18.2...rsql_driver_fwf-v0.18.3) - 2025-05-16

### Other
- update to Rust 1.87.0
- update Cargo.toml dependencies

## `rsql_driver_file` - [0.18.3](https://github.com/theseus-rs/rsql/compare/rsql_driver_file-v0.18.2...rsql_driver_file-v0.18.3) - 2025-05-16

### Other
- update to Rust 1.87.0
- update Cargo.toml dependencies

## `rsql_driver_excel` - [0.18.3](https://github.com/theseus-rs/rsql/compare/rsql_driver_excel-v0.18.2...rsql_driver_excel-v0.18.3) - 2025-05-16

### Other
- update to Rust 1.87.0
- update Cargo.toml dependencies

## `rsql_driver_dynamodb` - [0.18.3](https://github.com/theseus-rs/rsql/compare/rsql_driver_dynamodb-v0.18.2...rsql_driver_dynamodb-v0.18.3) - 2025-05-16

### Other
- update to Rust 1.87.0
- update Cargo.toml dependencies

## `rsql_driver_duckdb` - [0.18.3](https://github.com/theseus-rs/rsql/compare/rsql_driver_duckdb-v0.18.2...rsql_driver_duckdb-v0.18.3) - 2025-05-16

### Other
- update to Rust 1.87.0
- update Cargo.toml dependencies

## `rsql_driver_cockroachdb` - [0.18.3](https://github.com/theseus-rs/rsql/compare/rsql_driver_cockroachdb-v0.18.2...rsql_driver_cockroachdb-v0.18.3) - 2025-05-16

### Other
- update to Rust 1.87.0
- update Cargo.toml dependencies

## `rsql_driver_postgresql` - [0.18.3](https://github.com/theseus-rs/rsql/compare/rsql_driver_postgresql-v0.18.2...rsql_driver_postgresql-v0.18.3) - 2025-05-16

### Other
- update to Rust 1.87.0
- update Cargo.toml dependencies

## `rsql_driver_bzip2` - [0.18.3](https://github.com/theseus-rs/rsql/compare/rsql_driver_bzip2-v0.18.2...rsql_driver_bzip2-v0.18.3) - 2025-05-16

### Other
- update to Rust 1.87.0
- update Cargo.toml dependencies

## `rsql_driver_csv` - [0.18.3](https://github.com/theseus-rs/rsql/compare/rsql_driver_csv-v0.18.2...rsql_driver_csv-v0.18.3) - 2025-05-16

### Other
- update to Rust 1.87.0
- update Cargo.toml dependencies

## `rsql_driver_delimited` - [0.18.3](https://github.com/theseus-rs/rsql/compare/rsql_driver_delimited-v0.18.2...rsql_driver_delimited-v0.18.3) - 2025-05-16

### Other
- update to Rust 1.87.0
- update Cargo.toml dependencies

## `rsql_driver_brotli` - [0.18.3](https://github.com/theseus-rs/rsql/compare/rsql_driver_brotli-v0.18.2...rsql_driver_brotli-v0.18.3) - 2025-05-16

### Other
- update to Rust 1.87.0
- update Cargo.toml dependencies

## `rsql_driver_avro` - [0.18.3](https://github.com/theseus-rs/rsql/compare/rsql_driver_avro-v0.18.2...rsql_driver_avro-v0.18.3) - 2025-05-16

### Other
- update to Rust 1.87.0
- update Cargo.toml dependencies

## `rsql_driver_arrow` - [0.18.3](https://github.com/theseus-rs/rsql/compare/rsql_driver_arrow-v0.18.2...rsql_driver_arrow-v0.18.3) - 2025-05-16

### Other
- update to Rust 1.87.0
- update Cargo.toml dependencies

## `rsql_driver_polars` - [0.18.3](https://github.com/theseus-rs/rsql/compare/rsql_driver_polars-v0.18.2...rsql_driver_polars-v0.18.3) - 2025-05-16

### Other
- update to Rust 1.87.0
- update Cargo.toml dependencies

## `rsql_driver` - [0.18.3](https://github.com/theseus-rs/rsql/compare/rsql_driver-v0.18.2...rsql_driver-v0.18.3) - 2025-05-16

### Other
- update to Rust 1.87.0
- update Cargo.toml dependencies

## `rsql_repl` - [0.18.3](https://github.com/theseus-rs/rsql/compare/rsql_repl-v0.18.2...rsql_driver-v0.18.3) - 2025-05-16

### Other
- update to Rust 1.87.0
- update Cargo.toml dependencies

## `rsql_cli` - [0.18.2](https://github.com/theseus-rs/rsql/compare/v0.18.1...v0.18.2) - 2025-05-15

### Added
- update file drivers to support wasm

### Other
- update Cargo.toml dependencies

## `rsql_core` - [0.18.2](https://github.com/theseus-rs/rsql/compare/rsql_core-v0.18.1...rsql_core-v0.18.2) - 2025-05-15

### Added
- update file drivers to support wasm

## `rsql_formatters` - [0.18.2](https://github.com/theseus-rs/rsql/compare/rsql_formatters-v0.18.1...rsql_formatters-v0.18.2) - 2025-05-15

### Other
- update Cargo.toml dependencies

## `rsql_drivers` - [0.18.2](https://github.com/theseus-rs/rsql/compare/rsql_drivers-v0.18.1...rsql_drivers-v0.18.2) - 2025-05-15

### Added
- update file drivers to support wasm

## `rsql_driver_zstd` - [0.18.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_zstd-v0.18.1...rsql_driver_zstd-v0.18.2) - 2025-05-15

### Other
- update Cargo.toml dependencies

## `rsql_driver_yaml` - [0.18.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_yaml-v0.18.1...rsql_driver_yaml-v0.18.2) - 2025-05-15

### Added
- update file drivers to support wasm

## `rsql_driver_xz` - [0.18.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_xz-v0.18.1...rsql_driver_xz-v0.18.2) - 2025-05-15

### Other
- update Cargo.toml dependencies

## `rsql_driver_xml` - [0.18.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_xml-v0.18.1...rsql_driver_xml-v0.18.2) - 2025-05-15

### Added
- update file drivers to support wasm

## `rsql_driver_tsv` - [0.18.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_tsv-v0.18.1...rsql_driver_tsv-v0.18.2) - 2025-05-15

### Other
- update Cargo.toml dependencies

## `rsql_driver_sqlserver` - [0.18.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_sqlserver-v0.18.1...rsql_driver_sqlserver-v0.18.2) - 2025-05-15

### Other
- update Cargo.toml dependencies

## `rsql_driver_snowflake` - [0.18.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_snowflake-v0.18.1...rsql_driver_snowflake-v0.18.2) - 2025-05-15

### Other
- update Cargo.toml dependencies

## `rsql_driver_s3` - [0.18.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_s3-v0.18.1...rsql_driver_s3-v0.18.2) - 2025-05-15

### Other
- update Cargo.toml dependencies

## `rsql_driver_rusqlite` - [0.18.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_rusqlite-v0.18.1...rsql_driver_rusqlite-v0.18.2) - 2025-05-15

### Other
- update Cargo.toml dependencies

## `rsql_driver_sqlite` - [0.18.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_sqlite-v0.18.1...rsql_driver_sqlite-v0.18.2) - 2025-05-15

### Other
- update Cargo.toml dependencies

## `rsql_driver_redshift` - [0.18.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_redshift-v0.18.1...rsql_driver_redshift-v0.18.2) - 2025-05-15

### Other
- update Cargo.toml dependencies

## `rsql_driver_postgres` - [0.18.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_postgres-v0.18.1...rsql_driver_postgres-v0.18.2) - 2025-05-15

### Other
- update Cargo.toml dependencies

## `rsql_driver_parquet` - [0.18.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_parquet-v0.18.1...rsql_driver_parquet-v0.18.2) - 2025-05-15

### Other
- update Cargo.toml dependencies

## `rsql_driver_orc` - [0.18.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_orc-v0.18.1...rsql_driver_orc-v0.18.2) - 2025-05-15

### Added
- update file drivers to support wasm

## `rsql_driver_ods` - [0.18.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_ods-v0.18.1...rsql_driver_ods-v0.18.2) - 2025-05-15

### Other
- update Cargo.toml dependencies

## `rsql_driver_mariadb` - [0.18.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_mariadb-v0.18.1...rsql_driver_mariadb-v0.18.2) - 2025-05-15

### Other
- update Cargo.toml dependencies

## `rsql_driver_mysql` - [0.18.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_mysql-v0.18.1...rsql_driver_mysql-v0.18.2) - 2025-05-15

### Other
- update Cargo.toml dependencies

## `rsql_driver_lz4` - [0.18.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_lz4-v0.18.1...rsql_driver_lz4-v0.18.2) - 2025-05-15

### Other
- update Cargo.toml dependencies

## `rsql_driver_libsql` - [0.18.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_libsql-v0.18.1...rsql_driver_libsql-v0.18.2) - 2025-05-15

### Other
- update Cargo.toml dependencies

## `rsql_driver_jsonl` - [0.18.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_jsonl-v0.18.1...rsql_driver_jsonl-v0.18.2) - 2025-05-15

### Other
- update Cargo.toml dependencies

## `rsql_driver_json` - [0.18.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_json-v0.18.1...rsql_driver_json-v0.18.2) - 2025-05-15

### Other
- update Cargo.toml dependencies

## `rsql_driver_http` - [0.18.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_http-v0.18.1...rsql_driver_http-v0.18.2) - 2025-05-15

### Other
- update Cargo.toml dependencies

## `rsql_driver_https` - [0.18.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_https-v0.18.1...rsql_driver_https-v0.18.2) - 2025-05-15

### Added
- update file drivers to support wasm

## `rsql_driver_gzip` - [0.18.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_gzip-v0.18.1...rsql_driver_gzip-v0.18.2) - 2025-05-15

### Other
- update Cargo.toml dependencies

## `rsql_driver_fwf` - [0.18.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_fwf-v0.18.1...rsql_driver_fwf-v0.18.2) - 2025-05-15

### Added
- update file drivers to support wasm

## `rsql_driver_file` - [0.18.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_file-v0.18.1...rsql_driver_file-v0.18.2) - 2025-05-15

### Other
- update Cargo.toml dependencies

## `rsql_driver_excel` - [0.18.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_excel-v0.18.1...rsql_driver_excel-v0.18.2) - 2025-05-15

### Added
- update file drivers to support wasm

## `rsql_driver_dynamodb` - [0.18.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_dynamodb-v0.18.1...rsql_driver_dynamodb-v0.18.2) - 2025-05-15

### Fixed
- correct dynamodb row attribute retrieval

## `rsql_driver_duckdb` - [0.18.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_duckdb-v0.18.1...rsql_driver_duckdb-v0.18.2) - 2025-05-15

### Other
- update Cargo.toml dependencies

## `rsql_driver_cockroachdb` - [0.18.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_cockroachdb-v0.18.1...rsql_driver_cockroachdb-v0.18.2) - 2025-05-15

### Other
- update Cargo.toml dependencies

## `rsql_driver_postgresql` - [0.18.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_postgresql-v0.18.1...rsql_driver_postgresql-v0.18.2) - 2025-05-15

### Other
- update Cargo.toml dependencies

## `rsql_driver_bzip2` - [0.18.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_bzip2-v0.18.1...rsql_driver_bzip2-v0.18.2) - 2025-05-15

### Other
- update Cargo.toml dependencies

## `rsql_driver_csv` - [0.18.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_csv-v0.18.1...rsql_driver_csv-v0.18.2) - 2025-05-15

### Other
- update Cargo.toml dependencies

## `rsql_driver_delimited` - [0.18.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_delimited-v0.18.1...rsql_driver_delimited-v0.18.2) - 2025-05-15

### Other
- update Cargo.toml dependencies

## `rsql_driver_brotli` - [0.18.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_brotli-v0.18.1...rsql_driver_brotli-v0.18.2) - 2025-05-15

### Other
- update Cargo.toml dependencies

## `rsql_driver_avro` - [0.18.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_avro-v0.18.1...rsql_driver_avro-v0.18.2) - 2025-05-15

### Other
- update Cargo.toml dependencies

## `rsql_driver_arrow` - [0.18.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_arrow-v0.18.1...rsql_driver_arrow-v0.18.2) - 2025-05-15

### Other
- update Cargo.toml dependencies

## `rsql_driver_polars` - [0.18.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_polars-v0.18.1...rsql_driver_polars-v0.18.2) - 2025-05-15

### Added
- update file drivers to support wasm

## `rsql_driver` - [0.18.2](https://github.com/theseus-rs/rsql/compare/rsql_driver-v0.18.1...rsql_driver-v0.18.2) - 2025-05-15

### Other
- update Cargo.toml dependencies

## `rsql_repl` - [0.18.2](https://github.com/theseus-rs/rsql/releases/tag/rsql_repl-v0.18.2) - 2025-05-06

### Other
- update to Rust 1.86.0
- update benchmark runner

## `rsql_cli` - [0.18.1](https://github.com/theseus-rs/rsql/compare/v0.18.0...v0.18.1) - 2025-03-27

### Added
- add dynamodb driver

## `rsql_core` - [0.18.1](https://github.com/theseus-rs/rsql/compare/rsql_core-v0.18.0...rsql_core-v0.18.1) - 2025-03-27

### Added
- add dynamodb driver

## `rsql_drivers` - [0.18.1](https://github.com/theseus-rs/rsql/compare/rsql_drivers-v0.18.0...rsql_drivers-v0.18.1) - 2025-03-27

### Added
- add dynamodb driver

## `rsql_driver_s3` - [0.18.1](https://github.com/theseus-rs/rsql/compare/rsql_driver_s3-v0.18.0...rsql_driver_s3-v0.18.1) - 2025-03-27

### Fixed
- correct s3 driver password

## `rsql_driver_dynamodb` - [0.18.1](https://github.com/theseus-rs/rsql/releases/tag/rsql_driver_dynamodb-v0.18.1) - 2025-03-27

### Added
- add dynamodb driver

## `rsql_cli` - [0.18.0](https://github.com/theseus-rs/rsql/compare/v0.17.2...v0.18.0) - 2025-03-25

### Added
- add brotli, bzip2, gzip, lz4, xz, and zstd drivers
- add truncate_ragged_lines parameter to csv, delimited and tsv drivers

### Fixed
- correct s3 driver usage to work with aws s3 uri format and cli configurations

### Other
- update getrandom=0.3.2
- create standalone rsql_driver::DriverManager and refactor file, http, https and s3 drivers into separate crates
- update formatters to support wasm
- correct test failure for mac/arm
- update dependencies
- replace chrono with jiff
- update Cargo.toml dependencies

## `rsql_core` - [0.18.0](https://github.com/theseus-rs/rsql/compare/rsql_core-v0.17.2...rsql_core-v0.18.0) - 2025-03-25

### Added
- add brotli, bzip2, gzip, lz4, xz, and zstd drivers

### Other
- update getrandom=0.3.2
- create standalone rsql_driver::DriverManager and refactor file, http, https and s3 drivers into separate crates
- update formatters to support wasm

## `rsql_formatters` - [0.18.0](https://github.com/theseus-rs/rsql/compare/rsql_formatters-v0.17.2...rsql_formatters-v0.18.0) - 2025-03-25

### Other
- update formatters to support wasm

## `rsql_drivers` - [0.18.0](https://github.com/theseus-rs/rsql/compare/rsql_drivers-v0.17.2...rsql_drivers-v0.18.0) - 2025-03-25

### Added
- add brotli, bzip2, gzip, lz4, xz, and zstd drivers

### Other
- update getrandom=0.3.2
- correct test failure for mac/arm
- create standalone rsql_driver::DriverManager and refactor file, http, https and s3 drivers into separate crates
- update formatters to support wasm

## `rsql_driver_zstd` - [0.18.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_zstd-v0.17.2...rsql_driver_zstd-v0.18.0) - 2025-03-25

### Added
- add brotli, bzip2, gzip, lz4, xz, and zstd drivers

### Fixed
- adjust file paths for windows

## `rsql_driver_yaml` - [0.18.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_yaml-v0.17.2...rsql_driver_yaml-v0.18.0) - 2025-03-25

### Added
- add brotli, bzip2, gzip, lz4, xz, and zstd drivers

## `rsql_driver_xz` - [0.18.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_xz-v0.17.2...rsql_driver_xz-v0.18.0) - 2025-03-25

### Added
- add brotli, bzip2, gzip, lz4, xz, and zstd drivers

### Fixed
- adjust file paths for windows

## `rsql_driver_xml` - [0.18.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_xml-v0.17.2...rsql_driver_xml-v0.18.0) - 2025-03-25

### Added
- add brotli, bzip2, gzip, lz4, xz, and zstd drivers

## `rsql_driver_tsv` - [0.18.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_tsv-v0.17.2...rsql_driver_tsv-v0.18.0) - 2025-03-25

### Added
- add brotli, bzip2, gzip, lz4, xz, and zstd drivers
- add truncate_ragged_lines parameter to csv, delimited and tsv drivers

## `rsql_driver_sqlserver` - [0.18.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_sqlserver-v0.17.2...rsql_driver_sqlserver-v0.18.0) - 2025-03-25

### Other
- replace chrono with jiff

## `rsql_driver_snowflake` - [0.18.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_snowflake-v0.17.2...rsql_driver_snowflake-v0.18.0) - 2025-03-25

### Other
- replace chrono with jiff

## `rsql_driver_s3` - [0.18.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_s3-v0.17.2...rsql_driver_s3-v0.18.0) - 2025-03-25

### Fixed
- correct s3 driver usage to work with aws s3 uri format and cli configurations

### Other
- create standalone rsql_driver::DriverManager and refactor file, http, https and s3 drivers into separate crates

## `rsql_driver_rusqlite` - [0.18.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_rusqlite-v0.17.2...rsql_driver_rusqlite-v0.18.0) - 2025-03-25

### Added
- add brotli, bzip2, gzip, lz4, xz, and zstd drivers

## `rsql_driver_sqlite` - [0.18.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_sqlite-v0.17.2...rsql_driver_sqlite-v0.18.0) - 2025-03-25

### Added
- add brotli, bzip2, gzip, lz4, xz, and zstd drivers

## `rsql_driver_redshift` - [0.18.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_redshift-v0.17.2...rsql_driver_redshift-v0.18.0) - 2025-03-25

### Added
- add brotli, bzip2, gzip, lz4, xz, and zstd drivers

## `rsql_driver_postgres` - [0.18.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_postgres-v0.17.2...rsql_driver_postgres-v0.18.0) - 2025-03-25

### Added
- add brotli, bzip2, gzip, lz4, xz, and zstd drivers

### Other
- replace chrono with jiff

## `rsql_driver_parquet` - [0.18.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_parquet-v0.17.2...rsql_driver_parquet-v0.18.0) - 2025-03-25

### Added
- add brotli, bzip2, gzip, lz4, xz, and zstd drivers

## `rsql_driver_orc` - [0.18.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_orc-v0.17.2...rsql_driver_orc-v0.18.0) - 2025-03-25

### Added
- add brotli, bzip2, gzip, lz4, xz, and zstd drivers

## `rsql_driver_ods` - [0.18.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_ods-v0.17.2...rsql_driver_ods-v0.18.0) - 2025-03-25

### Added
- add brotli, bzip2, gzip, lz4, xz, and zstd drivers

## `rsql_driver_mariadb` - [0.18.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_mariadb-v0.17.2...rsql_driver_mariadb-v0.18.0) - 2025-03-25

### Added
- add brotli, bzip2, gzip, lz4, xz, and zstd drivers

## `rsql_driver_mysql` - [0.18.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_mysql-v0.17.2...rsql_driver_mysql-v0.18.0) - 2025-03-25

### Other
- replace chrono with jiff

## `rsql_driver_lz4` - [0.18.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_lz4-v0.17.2...rsql_driver_lz4-v0.18.0) - 2025-03-25

### Added
- add brotli, bzip2, gzip, lz4, xz, and zstd drivers

### Fixed
- adjust file paths for windows

## `rsql_driver_libsql` - [0.18.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_libsql-v0.17.2...rsql_driver_libsql-v0.18.0) - 2025-03-25

### Other
- update Cargo.toml dependencies

## `rsql_driver_jsonl` - [0.18.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_jsonl-v0.17.2...rsql_driver_jsonl-v0.18.0) - 2025-03-25

### Added
- add brotli, bzip2, gzip, lz4, xz, and zstd drivers

## `rsql_driver_json` - [0.18.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_json-v0.17.2...rsql_driver_json-v0.18.0) - 2025-03-25

### Added
- add brotli, bzip2, gzip, lz4, xz, and zstd drivers

## `rsql_driver_http` - [0.18.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_http-v0.17.2...rsql_driver_http-v0.18.0) - 2025-03-25

### Added
- add brotli, bzip2, gzip, lz4, xz, and zstd drivers

### Other
- create standalone rsql_driver::DriverManager and refactor file, http, https and s3 drivers into separate crates

## `rsql_driver_https` - [0.18.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_https-v0.17.2...rsql_driver_https-v0.18.0) - 2025-03-25

### Added
- add brotli, bzip2, gzip, lz4, xz, and zstd drivers

### Fixed
- correct s3 driver usage to work with aws s3 uri format and cli configurations

### Other
- create standalone rsql_driver::DriverManager and refactor file, http, https and s3 drivers into separate crates

## `rsql_driver_gzip` - [0.18.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_gzip-v0.17.2...rsql_driver_gzip-v0.18.0) - 2025-03-25

### Added
- add brotli, bzip2, gzip, lz4, xz, and zstd drivers

### Fixed
- adjust file paths for windows

## `rsql_driver_fwf` - [0.18.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_fwf-v0.17.2...rsql_driver_fwf-v0.18.0) - 2025-03-25

### Added
- add brotli, bzip2, gzip, lz4, xz, and zstd drivers

## `rsql_driver_file` - [0.18.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_file-v0.17.2...rsql_driver_file-v0.18.0) - 2025-03-25

### Added
- add brotli, bzip2, gzip, lz4, xz, and zstd drivers

### Other
- create standalone rsql_driver::DriverManager and refactor file, http, https and s3 drivers into separate crates

## `rsql_driver_excel` - [0.18.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_excel-v0.17.2...rsql_driver_excel-v0.18.0) - 2025-03-25

### Added
- add brotli, bzip2, gzip, lz4, xz, and zstd drivers

## `rsql_driver_duckdb` - [0.18.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_duckdb-v0.17.2...rsql_driver_duckdb-v0.18.0) - 2025-03-25

### Added
- add brotli, bzip2, gzip, lz4, xz, and zstd drivers

### Other
- update dependencies
- replace chrono with jiff

## `rsql_driver_cockroachdb` - [0.18.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_cockroachdb-v0.17.2...rsql_driver_cockroachdb-v0.18.0) - 2025-03-25

### Added
- add brotli, bzip2, gzip, lz4, xz, and zstd drivers

## `rsql_driver_postgresql` - [0.18.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_postgresql-v0.17.2...rsql_driver_postgresql-v0.18.0) - 2025-03-25

### Other
- replace chrono with jiff

## `rsql_driver_bzip2` - [0.18.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_bzip2-v0.17.2...rsql_driver_bzip2-v0.18.0) - 2025-03-25

### Added
- add brotli, bzip2, gzip, lz4, xz, and zstd drivers

### Fixed
- adjust file paths for windows

## `rsql_driver_csv` - [0.18.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_csv-v0.17.2...rsql_driver_csv-v0.18.0) - 2025-03-25

### Added
- add brotli, bzip2, gzip, lz4, xz, and zstd drivers
- add truncate_ragged_lines parameter to csv, delimited and tsv drivers

### Other
- update dependencies

## `rsql_driver_delimited` - [0.18.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_delimited-v0.17.2...rsql_driver_delimited-v0.18.0) - 2025-03-25

### Added
- add brotli, bzip2, gzip, lz4, xz, and zstd drivers
- add truncate_ragged_lines parameter to csv, delimited and tsv drivers

## `rsql_driver_brotli` - [0.18.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_brotli-v0.17.2...rsql_driver_brotli-v0.18.0) - 2025-03-25

### Added
- add brotli, bzip2, gzip, lz4, xz, and zstd drivers

### Fixed
- adjust file paths for windows

## `rsql_driver_avro` - [0.18.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_avro-v0.17.2...rsql_driver_avro-v0.18.0) - 2025-03-25

### Added
- add brotli, bzip2, gzip, lz4, xz, and zstd drivers

### Other
- update dependencies

## `rsql_driver_arrow` - [0.18.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_arrow-v0.17.2...rsql_driver_arrow-v0.18.0) - 2025-03-25

### Added
- add brotli, bzip2, gzip, lz4, xz, and zstd drivers

## `rsql_driver_polars` - [0.18.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_polars-v0.17.2...rsql_driver_polars-v0.18.0) - 2025-03-25

### Other
- replace chrono with jiff

## `rsql_driver` - [0.18.0](https://github.com/theseus-rs/rsql/compare/rsql_driver-v0.17.2...rsql_driver-v0.18.0) - 2025-03-25

### Other
- update getrandom=0.3.2
- correct test failure for mac/arm
- create standalone rsql_driver::DriverManager and refactor file, http, https and s3 drivers into separate crates
- update formatters to support wasm
- update dependencies
- replace chrono with jiff

## `rsql_driver_zstd` - [0.18.0](https://github.com/theseus-rs/rsql/releases/tag/rsql_driver_zstd-v0.18.0) - 2025-03-25

### Added
- add brotli, bzip2, gzip, lz4, xz, and zstd drivers

### Fixed
- adjust file paths for windows

## `rsql_driver_xz` - [0.18.0](https://github.com/theseus-rs/rsql/releases/tag/rsql_driver_xz-v0.18.0) - 2025-03-25

### Added
- add brotli, bzip2, gzip, lz4, xz, and zstd drivers

### Fixed
- adjust file paths for windows

## `rsql_driver_s3` - [0.18.0](https://github.com/theseus-rs/rsql/releases/tag/rsql_driver_s3-v0.18.0) - 2025-03-25

### Fixed
- correct s3 driver usage to work with aws s3 uri format and cli configurations

### Other
- Merge branch 'main' into release-plz-2025-03-12T19-44-32Z
- create standalone rsql_driver::DriverManager and refactor file, http, https and s3 drivers into separate crates

## `rsql_driver_lz4` - [0.18.0](https://github.com/theseus-rs/rsql/releases/tag/rsql_driver_lz4-v0.18.0) - 2025-03-25

### Added
- add brotli, bzip2, gzip, lz4, xz, and zstd drivers

### Fixed
- adjust file paths for windows

## `rsql_driver_http` - [0.18.0](https://github.com/theseus-rs/rsql/releases/tag/rsql_driver_http-v0.18.0) - 2025-03-25

### Added
- add brotli, bzip2, gzip, lz4, xz, and zstd drivers

### Other
- create standalone rsql_driver::DriverManager and refactor file, http, https and s3 drivers into separate crates

## `rsql_driver_https` - [0.18.0](https://github.com/theseus-rs/rsql/releases/tag/rsql_driver_https-v0.18.0) - 2025-03-25

### Added
- add brotli, bzip2, gzip, lz4, xz, and zstd drivers

### Fixed
- correct s3 driver usage to work with aws s3 uri format and cli configurations

### Other
- create standalone rsql_driver::DriverManager and refactor file, http, https and s3 drivers into separate crates

## `rsql_driver_gzip` - [0.18.0](https://github.com/theseus-rs/rsql/releases/tag/rsql_driver_gzip-v0.18.0) - 2025-03-25

### Added
- add brotli, bzip2, gzip, lz4, xz, and zstd drivers

### Fixed
- adjust file paths for windows

## `rsql_driver_file` - [0.18.0](https://github.com/theseus-rs/rsql/releases/tag/rsql_driver_file-v0.18.0) - 2025-03-25

### Added
- add brotli, bzip2, gzip, lz4, xz, and zstd drivers

### Other
- create standalone rsql_driver::DriverManager and refactor file, http, https and s3 drivers into separate crates

## `rsql_driver_bzip2` - [0.18.0](https://github.com/theseus-rs/rsql/releases/tag/rsql_driver_bzip2-v0.18.0) - 2025-03-25

### Added
- add brotli, bzip2, gzip, lz4, xz, and zstd drivers

### Fixed
- adjust file paths for windows

## `rsql_driver_brotli` - [0.18.0](https://github.com/theseus-rs/rsql/releases/tag/rsql_driver_brotli-v0.18.0) - 2025-03-25

### Added
- add brotli, bzip2, gzip, lz4, xz, and zstd drivers

### Fixed
- adjust file paths for windows

## `rsql_cli` - [0.17.2](https://github.com/theseus-rs/rsql/compare/v0.17.1...v0.17.2) - 2025-03-11

### Added
- add Apache ORC driver
- add fixed width format (fwf) driver
- update embedded postgresql version to 17.4.0

### Fixed
- remove use of s3 client force_path_style(true)
- update l10n translations for bail command
- change default s3 port from 80 to 443

### Other
- correct mariadb dependencies

## `rsql_core` - [0.17.2](https://github.com/theseus-rs/rsql/compare/rsql_core-v0.17.1...rsql_core-v0.17.2) - 2025-03-11

### Added
- add Apache ORC driver
- add fixed width format (fwf) driver

### Fixed
- update l10n translations for bail command

## `rsql_drivers` - [0.17.2](https://github.com/theseus-rs/rsql/compare/rsql_drivers-v0.17.1...rsql_drivers-v0.17.2) - 2025-03-11

### Added
- add Apache ORC driver
- add fixed width format (fwf) driver

### Fixed
- remove use of s3 client force_path_style(true)
- change default s3 port from 80 to 443

## `rsql_driver_postgres` - [0.17.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_postgres-v0.17.1...rsql_driver_postgres-v0.17.2) - 2025-03-11

### Added
- update embedded postgresql version to 17.4.0

## `rsql_driver_orc` - [0.17.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_orc-v0.17.1...rsql_driver_orc-v0.17.2) - 2025-03-11

### Added
- add Apache ORC driver

## `rsql_driver_mariadb` - [0.17.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_mariadb-v0.17.1...rsql_driver_mariadb-v0.17.2) - 2025-03-11

### Other
- correct mariadb dependencies

## `rsql_driver_fwf` - [0.17.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_fwf-v0.17.1...rsql_driver_fwf-v0.17.2) - 2025-03-11

### Added
- add Apache ORC driver
- add fixed width format (fwf) driver

## `rsql_driver_postgresql` - [0.17.2](https://github.com/theseus-rs/rsql/compare/rsql_driver_postgresql-v0.17.1...rsql_driver_postgresql-v0.17.2) - 2025-03-11

### Added
- update embedded postgresql version to 17.4.0

## `rsql_drivers` - [0.17.1](https://github.com/theseus-rs/rsql/compare/rsql_drivers-v0.17.0...rsql_drivers-v0.17.1) - 2025-03-06

### Added

- pass parameters to file driver from http, https and s3 drivers
- add s3 driver

## `rsql_cli` - [0.17.0](https://github.com/theseus-rs/rsql/compare/v0.16.0...v0.17.0) - 2025-02-27

### Added

- add CLI options for configuring result output
- add Value::Decimal

### Fixed

- correct integration test failures on linux
- add postgres driver uuid support
- correct postgres driver decimal support

### Other

- add driver documentation
- [**breaking**] refactor drivers connect interface
- [**breaking**] remove Value::Json and replace it with Value::Map/Value::Array

## `rsql_core` - [0.17.0](https://github.com/theseus-rs/rsql/compare/rsql_core-v0.16.0...rsql_core-v0.17.0) - 2025-02-27

### Added

- add CLI options for configuring result output

### Other

- add driver documentation
- [**breaking**] refactor drivers connect interface

## `rsql_formatters` - [0.17.0](https://github.com/theseus-rs/rsql/compare/rsql_formatters-v0.16.0...rsql_formatters-v0.17.0) - 2025-02-27

### Other

- add driver documentation

## `rsql_drivers` - [0.17.0](https://github.com/theseus-rs/rsql/compare/rsql_drivers-v0.16.0...rsql_drivers-v0.17.0) - 2025-02-27

### Other

- add driver documentation
- [**breaking**] refactor drivers connect interface

## `rsql_driver_yaml` - [0.17.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_yaml-v0.16.0...rsql_driver_yaml-v0.17.0) - 2025-02-27

### Other

- add driver documentation
- [**breaking**] refactor drivers connect interface

## `rsql_driver_xml` - [0.17.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_xml-v0.16.0...rsql_driver_xml-v0.17.0) - 2025-02-27

### Other

- add driver documentation
- [**breaking**] refactor drivers connect interface

## `rsql_driver_tsv` - [0.17.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_tsv-v0.16.0...rsql_driver_tsv-v0.17.0) - 2025-02-27

### Other

- add driver documentation
- [**breaking**] refactor drivers connect interface

## `rsql_driver_sqlserver` - [0.17.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_sqlserver-v0.16.0...rsql_driver_sqlserver-v0.17.0) - 2025-02-27

### Added

- add Value::Decimal

### Other

- [**breaking**] refactor drivers connect interface

## `rsql_driver_snowflake` - [0.17.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_snowflake-v0.16.0...rsql_driver_snowflake-v0.17.0) - 2025-02-27

### Other

- [**breaking**] refactor drivers connect interface

## `rsql_driver_rusqlite` - [0.17.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_rusqlite-v0.16.0...rsql_driver_rusqlite-v0.17.0) - 2025-02-27

### Other

- [**breaking**] refactor drivers connect interface

## `rsql_driver_sqlite` - [0.17.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_sqlite-v0.16.0...rsql_driver_sqlite-v0.17.0) - 2025-02-27

### Other

- [**breaking**] refactor drivers connect interface

## `rsql_driver_redshift` - [0.17.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_redshift-v0.16.0...rsql_driver_redshift-v0.17.0) - 2025-02-27

### Fixed

- correct integration test failures on linux

### Other

- [**breaking**] refactor drivers connect interface

## `rsql_driver_postgres` - [0.17.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_postgres-v0.16.0...rsql_driver_postgres-v0.17.0) - 2025-02-27

### Added

- add Value::Decimal

### Fixed

- add postgres driver uuid support
- correct postgres driver decimal support

### Other

- [**breaking**] remove Value::Json and replace it with Value::Map/Value::Array
- [**breaking**] refactor drivers connect interface

## `rsql_driver_parquet` - [0.17.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_parquet-v0.16.0...rsql_driver_parquet-v0.17.0) - 2025-02-27

### Other

- add driver documentation
- [**breaking**] refactor drivers connect interface

## `rsql_driver_ods` - [0.17.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_ods-v0.16.0...rsql_driver_ods-v0.17.0) - 2025-02-27

### Other

- add driver documentation
- [**breaking**] refactor drivers connect interface

## `rsql_driver_mariadb` - [0.17.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_mariadb-v0.16.0...rsql_driver_mariadb-v0.17.0) - 2025-02-27

### Fixed

- correct integration test failures on linux

### Other

- [**breaking**] refactor drivers connect interface

## `rsql_driver_mysql` - [0.17.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_mysql-v0.16.0...rsql_driver_mysql-v0.17.0) - 2025-02-27

### Added

- add Value::Decimal

### Fixed

- correct integration test failures on linux

### Other

- [**breaking**] remove Value::Json and replace it with Value::Map/Value::Array
- [**breaking**] refactor drivers connect interface

## `rsql_driver_libsql` - [0.17.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_libsql-v0.16.0...rsql_driver_libsql-v0.17.0) - 2025-02-27

### Other

- [**breaking**] refactor drivers connect interface

## `rsql_driver_jsonl` - [0.17.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_jsonl-v0.16.0...rsql_driver_jsonl-v0.17.0) - 2025-02-27

### Other

- add driver documentation
- [**breaking**] refactor drivers connect interface

## `rsql_driver_json` - [0.17.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_json-v0.16.0...rsql_driver_json-v0.17.0) - 2025-02-27

### Other

- add driver documentation
- [**breaking**] refactor drivers connect interface

## `rsql_driver_excel` - [0.17.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_excel-v0.16.0...rsql_driver_excel-v0.17.0) - 2025-02-27

### Other

- add driver documentation
- [**breaking**] refactor drivers connect interface

## `rsql_driver_duckdb` - [0.17.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_duckdb-v0.16.0...rsql_driver_duckdb-v0.17.0) - 2025-02-27

### Other

- [**breaking**] refactor drivers connect interface

## `rsql_driver_csv` - [0.17.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_csv-v0.16.0...rsql_driver_csv-v0.17.0) - 2025-02-27

### Other

- add driver documentation
- [**breaking**] refactor drivers connect interface

## `rsql_driver_delimited` - [0.17.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_delimited-v0.16.0...rsql_driver_delimited-v0.17.0) - 2025-02-27

### Other

- add driver documentation
- [**breaking**] refactor drivers connect interface

## `rsql_driver_cockroachdb` - [0.17.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_cockroachdb-v0.16.0...rsql_driver_cockroachdb-v0.17.0) - 2025-02-27

### Other

- [**breaking**] refactor drivers connect interface

## `rsql_driver_postgresql` - [0.17.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_postgresql-v0.16.0...rsql_driver_postgresql-v0.17.0) - 2025-02-27

### Added

- add Value::Decimal

### Fixed

- add postgres driver uuid support

### Other

- [**breaking**] remove Value::Json and replace it with Value::Map/Value::Array
- [**breaking**] refactor drivers connect interface

## `rsql_driver_avro` - [0.17.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_avro-v0.16.0...rsql_driver_avro-v0.17.0) - 2025-02-27

### Other

- add driver documentation
- [**breaking**] refactor drivers connect interface

## `rsql_driver_test_utils` - [0.17.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_test_utils-v0.16.0...rsql_driver_test_utils-v0.17.0) - 2025-02-27

### Other

- add driver documentation

## `rsql_driver_arrow` - [0.17.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_arrow-v0.16.0...rsql_driver_arrow-v0.17.0) - 2025-02-27

### Other

- add driver documentation
- [**breaking**] refactor drivers connect interface

## `rsql_driver_polars` - [0.17.0](https://github.com/theseus-rs/rsql/compare/rsql_driver_polars-v0.16.0...rsql_driver_polars-v0.17.0) - 2025-02-27

### Other

- add driver documentation

## `rsql_driver` - [0.17.0](https://github.com/theseus-rs/rsql/compare/rsql_driver-v0.16.0...rsql_driver-v0.17.0) - 2025-02-27

### Added

- add Value::Decimal

### Other

- add driver documentation
- [**breaking**] remove Value::Json and replace it with Value::Map/Value::Array
- [**breaking**] refactor drivers connect interface

## `rsql` - [0.16.0](https://github.com/theseus-rs/rsql/compare/v0.15.4...v0.16.0) - 2025-02-20

### Added

- update to Rust 2024 edition
- add tls support to cockroachdb, mariadb, mysql, postgres, postgresql, redshift drivers

### Other

- refactor drivers into a crate per driver

## `rsql` - [0.15.4](https://github.com/theseus-rs/rsql/compare/v0.15.3...v0.15.4) - 2025-02-13

### Added

- add http and https drivers

### Other

- update documentation
- correct limit documentation
- update to Rust 1.84.0
- update colored=3.0.0, dark-light=2.0.0, file-type=0.2.2
- update to file_type=0.7.0
- update polars=0.46.0 and postgresql_embedded=0.17.5
- update dirs=6.0.0 and file-type=0.3.0
- add driver wasm builds
- update Cargo.toml dependencies

## `rsql` - [v0.15.3](https://github.com/theseus-rs/rsql/compare/v0.15.2...v0.15.3) - 2025-01-09

### Build

- upgrade cargo dist to 0.27.1
- update file_type to be a required dependency

### Chore

- update file_type to version 0.2.0
- update dependencies

### Docs

- correct formatting
- update documentation demos
- update demos

### Feat

- add xml driver
- add yaml driver
- add excel and ods drivers

## `rsql` - [v0.15.2](https://github.com/theseus-rs/rsql/compare/v0.15.1...v0.15.2) - 2025-01-06

### Build

- upgrade cargo dist to 0.27.0

### Docs

- update readme

### Fix

- conditionally include file driver based on feature

## `rsql` - [v0.15.1](https://github.com/theseus-rs/rsql/compare/v0.15.0...v0.15.1) - 2024-12-19

### Build

- update apple x64 build to use macos-13

### Docs

- add driver example
- correct typo in SECURITY.md

### Feat

- add Value::Map
- add support for additional polars data types
- provide detailed polars column metadata

### Fix

- correct postgresql metadata index column ordering

## `rsql` - [v0.15.0](https://github.com/theseus-rs/rsql/compare/v0.14.1...v0.15.0) - 2024-12-17

### Build

- upgrade to cargo dist 0.26.1
- remove disk cleaning step
- update to run on self hosted linux

### Chore

- update postgresql embedded default version to 17.2.0
- update dependencies in Cargo.toml and Cargo.lock
- update to Rust 1.83
- remove unused dependency

### Docs

- update demo screen casts

### Feat

- add From trait for Value
- add csv, delimited and tsv drivers
- add json and jsonl drivers
- add json and jsonl drivers
- add parquet driver
- add arrow ipc driver
- add avro driver

### Fix

- update polars drivers url format

### Refactor

- update polars based drivers to use <scheme>://<file> format
- [**breaking**] update duckdb, libsql, rusqlite and sqlite drivers to use <scheme>://<file> format

## `rsql` - [v0.14.1](https://github.com/theseus-rs/rsql/compare/v0.14.0...v0.14.1) - 2024-11-17

### Build

- update to Rust 1.82.0
- update to cargo-dist 0.23.0
- update dependencies

### Chore

- update default embedded postgresql version to 17.0.1 to support pgcrypto on mac
- update dependencies
- add Unicode-3.0 as an allowed license

### Docs

- update readme.md features

### Feat

- add CockroachDB driver

### Test

- correct tests

## `rsql` - [v0.14.0](https://github.com/theseus-rs/rsql/compare/v0.13.13...v0.14.0) - 2024-10-05

### Chore

- remove debug
- add FUNDING.yml
- fmt
- update lint macros

### Docs

- add redshift to list of drivers
- add completions docs

### Feat

- utilize redshift dialect, default Connection implementors to GenericDialect, change QueryMeta -> StatementMetadata
- update sql executor to integrate statement metadata and db metadata refresh on ddl changes
- dialect-aware db metadata, integrated within the sql completer
- metadata cache helper WIP
- metadata cache expires after one minute
- metadata cache for relevant drivers

### Fix

- fmt
- clippy
- libsql, match_statment

### Refactor

- [**breaking**] remove unnecessary Row struct
- add Row type alias
- [**breaking**] remove public access for individual drivers
- generalize cached metadata connection
- add connection url

### Test

- more tests for metadata and completer

## `rsql` - [v0.13.13](https://github.com/theseus-rs/rsql/compare/v0.13.12...v0.13.13) - 2024-10-02

### Build

- ignore RUSTSEC-2023-0086 and RUSTSEC-2024-0370
- update testcontainers dependencies
- update postgresql_embedded dependency to 0.17.2
- update codecov upload action
- remove postgres feature from testcontainers-module
- update codecov action
- attempt to run coverage on ubuntu 24
- update cargo audit command
- remove --all-features from coverage build
- correct cargo dist release failure

### Chore

- update postgresql_embedded and sqlx
- update deny exceptions

### Feat

- basic autocomplete of table names where metadata is available. add toggleShellCommand in effort to reduce boilerplate,
  add completions toggle command
- clean up ToggleShellCommand implementation
- refresh metadata on ddl changes
- update postgresql embedded to version 17
- WIP ddl keywords
- Drivers aware of sql dialects
- pre-execute query parsing to enable enhancements to repl control flow

### Fix

- revert sqlx from 0.8.2 to 0.7.4 to correct mysql and mariadb string conversion errors

### Refactor

- specialized trait for toggleable shell commands

### Test

- update postgresql tests to use posgresql-embedded on all plattforms
- only test redshift container on linux

## `rsql` - [v0.13.12](https://github.com/theseus-rs/rsql/compare/v0.13.11...v0.13.12) - 2024-09-03

### Build

- update cargo-dist to 0.22

### Docs

- update readme
- update query examples for windows
- update docs

### Fix

- rename exit in zh , duplicate with quit ,not unique

## `rsql` - [v0.13.11](https://github.com/theseus-rs/rsql/compare/v0.13.10...v0.13.11) - 2024-08-29

### Chore

- update README
- update driver docs

### Docs

- update demos
- add snowflake first query examples

### Feat

- change where user is specified in snowflake connection string

### Fix

- readme typo
- enable jwt-simple pure-rust feature, add test
- clippy fmt

## `rsql` - [v0.13.10](https://github.com/theseus-rs/rsql/compare/v0.13.9...v0.13.10) - 2024-08-26

### Build

- update postgresql_embedded to 0.16.2
- suppress audit error
- remove RUSTSEC-2024-0363 from ignore lists
- disable mysql container test on linux
- disable mysql tests
- update dependencies

### Chore

- fmt
- branch clean up

### Feat

- update postgresql embedded to 0.16.1
- snowflake driver
- snowflake driver tests
- add i18n support to expanded format
- snowflake driver tests and error enhancements
- add automatic update

### Fix

- correct duplicate locale i18n variable substitution
- update dependencies to address [RUSTSEC-2024-0363](https://rustsec.org/advisories/RUSTSEC-2024-0363.html)

## `rsql` - [v0.13.9](https://github.com/theseus-rs/rsql/compare/v0.13.8...v0.13.9) - 2024-08-09

### Build

- remove release support for the arm-unknown-linux-gnueabihf target

## `rsql` - [v0.13.8](https://github.com/theseus-rs/rsql/compare/v0.13.7...v0.13.8) - 2024-08-09

### Build

- update cargo dist to 0.20.0
- install cross compilation tools for release

## `rsql` - [v0.13.7](https://github.com/theseus-rs/rsql/compare/v0.13.6...v0.13.7) - 2024-08-09

### Build

- update dependencies
- update quick-xml
- remove rustls features
- update postgresql_embedded to use default features
- revert octocrab
- update regex
- revert test containers
- install nasm on windows
- reinstant cargo deny
- enable cargo deny
- remove duckdb and libsql benchmark tests
- disable denny check
- disable main branch benchmarks

### Feat

- update default embedded postgresql version from 16.3.0 to 16.4.0

### Fix

- stop and remove test containers at the end of tests

## `rsql` - [v0.13.6](https://github.com/theseus-rs/rsql/compare/v0.13.5...v0.13.6) - 2024-07-25

### Build

- update dependencies
- remove cache clearing github action
- update cargo dist
- revert database dependency updates
- update testcontainers
- update tiberius
- update sqlx and rusqlite
- update duckdb
- update to cargo-deny@0.14.24
- disable deny check
- add rust-toolchain.toml

### Fix

- corrected cfg error with rustc 1.80

## `rsql` - [v0.13.5](https://github.com/theseus-rs/rsql/compare/v0.13.4...v0.13.5) - 2024-07-07

### Build

- update postgresql_embedded to use rustls

## `rsql` - [v0.13.4](https://github.com/theseus-rs/rsql/compare/v0.13.3...v0.13.4) - 2024-07-07

### Build

- enable pedantic lints for drivers
- address lint errors
- enable pedantic lints for core
- pin dependencies
- unpin dependencies
- correct lint error
- update postgresql_embedded to 0.13.0
- update postgresql_embedded to 0.14.0
- update postgresql version
- remove caching to improve build stability
- upgrade cargo dist to 0.18.0
- revert changes to unreleased tabled version
- correct lint error

### Docs

- update documentation

### Feat

- localize expanded formatter
- add schemas command and driver schema metadata

### Fix

- correct issue where update check failure would prevent using the cli
- correct mysql/mariadb current schema logic
- store all schemas in metadata

### Refactor

- update default format to psql
- optimize metadata to only retrieve the current schema

### Test

- update expanded formatter tests

## `rsql` - [v0.13.3](https://github.com/theseus-rs/rsql/compare/v0.13.2...v0.13.3) - 2024-06-23

### Build

- update postgresql_embedded
- updates for new testcontainers version
- remove references to postgresql_archive
- update to use latest postgresql_embedded API
- correct clippy lint suggestion
- enable pedantic lints for formatters

### Feat

- add expanded format

### Test

- add expanded format test coverage

## `rsql` - [v0.13.2](https://github.com/theseus-rs/rsql/compare/v0.13.1...v0.13.2) - 2024-06-14

### Build

- update testcontainers dependency
- update tests for new testcontainers API
- update postgresql_embedded version
- correct linting errors
- update dependencies
- update license

### Docs

- update command localizations

### Feat

- add clipboard output option

### Test

- update drivers to run on macos
- update driver tests to run only on linux
- update clipboard tests
- update clipboard tests to run on linux GitHub action runners
- disable clipboard tests on linux

## `rsql` - [v0.13.1](https://github.com/theseus-rs/rsql/compare/v0.13.0...v0.13.1) - 2024-05-22

### Build

- correct linting errors
- update dependencies

### Docs

- add command demos
- fix reference to demo.gif
- enable build release before generating demos
- add locale command demo
- update gif generation configuration

### Feat

- add echo prompt option
- add echo highlighter

## `rsql` - [v0.13.0](https://github.com/theseus-rs/rsql/compare/v0.12.0...v0.13.0) - 2024-05-18

### Build

- update cargo dist to version 0.14.1
- replace tempdir with tempfile
- correct linting error

### Feat

- implement column metadata
- update embedded postgresql version to 16.3.0
- add mariadb and mysql column metadata
- add sqlserver column metadata
- add duckdb column metadata
- add describe command
- add support for abbreviated commands
- center table titles
- check for updates once every 24 hours

### Fix

- correct postgresql bit array implementation
- correct linting error
- add file size benchmark json adapter argument

### Refactor

- [**breaking**] add Value::Null and remove Option<Value> from Row interfaces
- remove primary_key from Index struct
- change update interval from 24 hours to once a week

### Test

- add postgresql driver tests
- remove carriage returns from describe command result for windows testing
- improve describe command test coverage
- add file size benchmark
- update expected test format
- improve update check code coverage
- correct test failures

## `rsql` - [v0.12.0](https://github.com/theseus-rs/rsql/compare/v0.11.2...v0.12.0) - 2024-05-04

### Build

- remove ignore for RUSTSEC-2024-0320; add ignore for RUSTSEC-2024-0336
- update dependencies

### Chore

- address lint errors
- address lint errors
- update testcontainers usage
- update system command zh translation

### Docs

- add description to system docs

### Feat

- display tables and indexes using formatter
- add mariadb driver
- add system command
- add tee command

### Refactor

- [**breaking**] create database metadata
- re-use database metadata between drivers for the same database

### Test

- update mysql and sqlserver tests
- update postgres and postgresql tests
- add mariadb integration test

## `rsql` - [v0.11.2](https://github.com/theseus-rs/rsql/compare/v0.11.1...v0.11.2) - 2024-04-14

### Build

- disable arm-unknown-musl-* builds

### Chore

- address clippy warning

### Feat

- add color cli argument
- convert localizations from language-country to langauge
- add languages he, ms, yi
- right align numeric data in tables

### Test

- update tests for language changes
- update test name

## `rsql` - [v0.11.1](https://github.com/theseus-rs/rsql/compare/v0.11.0...v0.11.1) - 2024-04-12

### Build

- use vendored openssl with sqlserver / tiberius
- update cargo dist

### Docs

- update readme to include SQL Server
- fix limit docs
- update crate description
- correct limit documentation
- update introduction

## `rsql` - [v0.11.0](https://github.com/theseus-rs/rsql/compare/v0.10.0...v0.11.0) - 2024-04-12

### Build

- correct mut reference
- correct mut reference
- change tiberius features
- disable sqlserver tests

### Chore

- update index sql

### Docs

- remove doc features
- correct typo
- correct error documentation

### Feat

- add sqlserver driver

### Fix

- corrected TLS connection failures on macos

### Refactor

- [**breaking**] update Connection execute/query to use &mut self

### Test

- remove unnecessary tests
- update sqlserver tests to run on linux only

## `rsql` - [v0.10.0](https://github.com/theseus-rs/rsql/compare/v0.9.0...v0.10.0) - 2024-04-11

### Build

- corrected build errors
- disable postgresql container testing on linux
- update codecov.io configuration
- remove cargo dist musl target

### Chore

- revert testcontainers-modules

### Feat

- add check for newer version on startup
- add check for newer version on startup
- add duckdb driver
- add duckdb indexes support

### Refactor

- rename disable_auto_update to disable_update_check
- [**breaking**] introduce Row struct to QueryResult to replace Vec
- [**breaking**] added QueryResult next()
- [**breaking**] remove QueryResult rows() function

### Test

- add duckdb benchmark

## `rsql` - [v0.9.0](https://github.com/theseus-rs/rsql/compare/v0.8.0...v0.9.0) - 2024-04-03

### Build

- update to build with the all feature
- revert benches to rsql_core
- update mysql driver
- update postgres and postgresql drivers
- update driver and formatter crates for release
- address feature configuration issues

### Chore

- update l10n
- remove libsql from all feature

### Feat

- add libsql driver

### Refactor

- [**breaking**] move drivers into rsql_drivers crate
- [**breaking**] move formatters into rsql_formatters crate
- [**breaking**] remove Results from Connection interface
- [**breaking**] rename Connection.stop() to Connection.close()
- [**breaking**] remove limit from connection trait

### Test

- update l10n test
- add libsql benches
- update test

## `rsql` - [v0.8.0](https://github.com/theseus-rs/rsql/compare/v0.7.4...v0.8.0) - 2024-03-30

### Build

- add docker build actions

### Chore

- address lint warnings
- address lint warnings
- add translations
- correct lint warnings
- add RUSTSEC-2023-0071 and RUSTSEC-2024-0320 to deny.toml

### Feat

- add sqlite format
- [**breaking**] add output command
- add changes command
- add rows command
- add postgres driver
- add limit command
- add mysql driver

### Fix

- correct windows test failure

### Refactor

- [**breaking**] move Results from FormatterOptions to Formatter.execute()
- [**breaking**] return exit code from evaluate

### Test

- update benchmarks
- update tests to evaluate exit code
- improve code coverage
- improve value test coverage
- improve postgres driver test coverage
- improve limit command test coverage
- add functional and benchmark tests
- disable container tests on ci/macos
- disable running mysql tests on ci/windows

## `rsql` - [v0.7.4](https://github.com/theseus-rs/rsql/compare/v0.7.3...v0.7.4) - 2024-03-26

### Chore

- update test to check for non-os specific string

### Docs

- update web docs

### Feat

- add read command
- add print command
- add indexes command
- add sleep command
- add markdown format
- add psql format

### Fix

- parameterize queries to avoid sqli
- correct ascii, plain and unicode format when there are no columns
- correct editor history not being tracked when enabled

### Test

- improve test coverage
- update command manager default test

## `rsql` - [v0.7.3](https://github.com/theseus-rs/rsql/compare/v0.7.2...v0.7.3) - 2024-03-25

### Chore

- update sqlite url format

### Docs

- correct supported locales link
- remove trailing period

### Feat

- additional localization
- provide help text on invalid command if available
- add rusqlite driver
- add plain format

### Fix

- correct unicode character width calculation
- corrected startup locale determination and banner message
- correct locale test
- suppress startup banner when commands or file are specified
- update benchmark tests for ShellBuilder changes

### Test

- improve test coverage

## `rsql` - [v0.7.2](https://github.com/theseus-rs/rsql/compare/v0.7.1...v0.7.2) - 2024-03-23

### Chore

- remove web analytics configuration

### Docs

- add comment to explain why a new editor is created for each loop
- correct typo

### Feat

- add configurable command identifier
- add postgresql support for timestampz
- add color command
- update history command to allow configuration
- add i18n support

### Fix

- correct linting error
- correct command case for german

### Test

- improve test coverage

## `rsql` - [v0.7.1](https://github.com/theseus-rs/rsql/compare/v0.7.0...v0.7.1) - 2024-03-22

### Bug

- no-op empty commands

### Chore

- remove change log generation
- update description

### Feat

- add support for PostgreSQL bit and bit varying
- add drivers command
- add result highlighter for html, json, jsonl, xml, and yamlå

### Test

- add postgresql and sqlite benchmarks
- improve test coverage

## `rsql` - [v0.7.0](https://github.com/theseus-rs/rsql/compare/v0.6.0...v0.7.0) - 2024-03-21

### Build

- pin cargo-deny to 0.14.16 to correct build failure

### Chore

- set branch for changelog

### Docs

- add security policy

### Feat

- add echo command
- allow shell output writer to be configured

### Refactor

- [**breaking**] refactor command and sql processing into executors
- change order of configuration in CommandOptions

## `rsql` - [v0.6.0](https://github.com/theseus-rs/rsql/compare/v0.5.2...v0.6.0) - 2024-03-20

### Build

- add changelog generation job

### Chore

- simplify column processing
- add github issue templates
- add pull request template

### Feat

- [**breaking**] run commands from file, stdin, or command line

### Refactor

- [**breaking**] refactory QueryResult to be an async trait

## `rsql` - [v0.5.2](https://github.com/theseus-rs/rsql/compare/v0.5.1...v0.5.2) - 2024-03-19

### Chore

- update screen cast
- add web analytics
- add web analytics

### Test

- improve test coverage

## `rsql` - [v0.5.1](https://github.com/theseus-rs/rsql/compare/v0.5.0...v0.5.1) - 2024-03-19

### Chore

- correct format error

### Feat

- add tsv formatter
- add json and jsonl formats
- add yaml format
- add xml format
- add html format

### Test

- improve test coverage

## `rsql` - [v0.5.0](https://github.com/theseus-rs/rsql/compare/v0.4.4...v0.5.0) - 2024-03-17

### Chore

- remove table header highlight
- [**breaking**] add custom Result and Error types
- [**breaking**] add custom Result and Error types

### Feat

- [**breaking**] add csv formatter

## `rsql` - [v0.4.4](https://github.com/theseus-rs/rsql/compare/v0.4.3...v0.4.4) - 2024-03-16

### Build

- remove armv5te support

## `rsql` - [v0.4.3](https://github.com/theseus-rs/rsql/compare/v0.4.2...v0.4.3) - 2024-03-16

### Bug

- correct usage of sqlx dependency when postgresql and sqlite features are not used

### Build

- make sqlx and optional dependency

### Chore

- correct lint warning
- disable progress indicator during tests
- revert failed release version

### Docs

- add downloads badge to readme

### Feat

- add progress indicator to long running operations

### Test

- update driver manager test to work without sqlite feature

## `rsql` - [v0.4.2](https://github.com/theseus-rs/rsql/compare/v0.4.1...v0.4.2) - 2024-03-16

### Chore

- upgrade postgresql-embedded
- add ci debug logging
- update RUST_LOG ci value
- update postgresql-embedded to 0.7.1
- enable RUST_BACKTRACE for ci builds
- remove config_dir from test

### Feat

- install postgresql embedded to rsql configuration directory

## `rsql` - [v0.4.1](https://github.com/theseus-rs/rsql/compare/v0.4.0...v0.4.1) - 2024-03-15

### Chore

- disable postgresql tests on windows
- remove invalid crate category

### Fix

- corrected sqlite conversion logic error where strings were treated as bytes

### Test

- add driver interface tests
- update postgresql tests to run in serial

## `rsql` - [v0.4.0](https://github.com/theseus-rs/rsql/compare/v0.3.0...v0.4.0) - 2024-03-14

### Chore

- update table tests to operate with windows line endings

### Docs

- correct history document formatting

### Feat

- [**breaking**] add shell and shellbuilder to facilitate configuring drivers, commands and formatters

### Test

- improve table formatter test coverage
- add table tests to improve coverage
- add command tests to increase coverage

## `rsql` - [v0.3.0](https://github.com/theseus-rs/rsql/compare/v0.2.1...v0.3.0) - 2024-03-13

### Chore

- increase code coverage error threshold

### Docs

- add initial command documentation

### Feat

- add support for postgresql void type

### Refactor

- [**breaking**] refactor modules to better align with usage
- [**breaking**] refactor results to support configurable output formatting

## `rsql` - [v0.2.1](https://github.com/theseus-rs/rsql/compare/v0.2.0...v0.2.1) - 2024-03-13

### Chore

- disable i686-unknown-freebsd artifact

### Docs

- add scaffolding for web documentation

## `rsql` - [v0.2.0](https://github.com/theseus-rs/rsql/compare/v0.1.4...v0.2.0) - 2024-03-13

### Chore

- add codecov.yml with initial thresholds

### Docs

- update website changelog configuration

### Feat

- convert byte results to base64 when printing results
- add option/command to bail on the first error

### Refactor

- [**breaking**] rename Commands to CommandManager
- [**breaking**] refactor Engine to Connection

## `rsql` - [v0.1.4](https://github.com/theseus-rs/rsql/compare/v0.1.3...v0.1.4) - 2024-03-12

### Feat

- allow commands in rsql_core to be configured by caller
- add ability to detect/set locale and display numeric data with locale format

### Internal

- disable sqlite as default database url when the sqlite feature is not enabled

## `rsql` - [v0.1.3](https://github.com/theseus-rs/rsql/compare/v0.1.2...v0.1.3) - 2024-03-12

### Build

- correct wix build error

### Docs

- add sql category
- update documentation links

## `rsql` - [v0.1.2](https://github.com/theseus-rs/rsql/compare/v0.1.1...v0.1.2) - 2024-03-12

### Build

- update oranda configuration
- use defined Oranda version
- remove program name and prefix from oranda configuration
- add program name and prefix to oranda configuration
- update oranda configuration for workspace

### Docs

- update project images
- update oranda build prefix
- add getting started screen cast
- add demo screen cast
- remove getting started markup
- add --all-targets to rustdoc arguments

### Test

- add command tests
- add disabled history test

## `rsql` - [v0.1.1](https://github.com/theseus-rs/rsql/compare/v0.1.0...v0.1.1) - 2024-03-11

### Build

- add release publish jobs for additional CPU architectures
- regenerate release.yml
- rename homebrew-rsql to homebrew-tap
- set build timeout to 60 minutes
- use macos-14 runner for release builds
- set build timeout to 60 minutes
- disable mips build and fast-fail
- update cargo dist to use the release draft created by release-drafter
- move cross architecture builds to post announcement
- disable failing builds; add apple and windows builds

### Docs

- add documentation configuration
- remove hyphen from command line
- add oranda configuration
- remove oranda link checking
- update to read change log from github releases

##

`rsql` - [v0.1.0](https://github.com/theseus-rs/rsql/compare/5b61f8ff37af505b7136f90846cfbff68b44628a...v0.1.0) -
2024-03-11

### Build

- remove cli benches and integration tests
- correct benchmark configuration

### Chore

- correct lint error

### Docs

- update readme documentation

### Feat

- initial project
- add ability to set configuration with environment variables

### Internal

- removed support for loading shell.color_mode from configuration file

### Test

- add cli tests
- remove main() test and refactored main() to increase code coverage

