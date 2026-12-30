# `rsql_driver_athena`

[![Documentation](https://docs.rs/rsql_driver_athena/badge.svg)](https://docs.rs/rsql_driver_athena)
[![Code Coverage](https://codecov.io/gh/theseus-rs/rsql/branch/main/graph/badge.svg)](https://codecov.io/gh/theseus-rs/rsql)
[![Latest version](https://img.shields.io/crates/v/rsql_driver_athena.svg)](https://crates.io/crates/rsql_driver_athena)
[![License](https://img.shields.io/crates/l/rsql_driver_athena)](https://github.com/theseus-rs/rsql#license)
[![Semantic Versioning](https://img.shields.io/badge/%E2%9A%99%EF%B8%8F_SemVer-2.0.0-blue)](https://semver.org/spec/v2.0.0.html)

`rsql_driver_athena` connects to Amazon Athena using the official AWS SDK for Rust
(`aws-sdk-athena`). It is a native-only driver and is enabled by rsql's `driver-athena` feature.

## Connection URL

```text
athena://[<access_key_id>:<secret_access_key>@][<host>[:<port>]][/<database>][?region=<region>][&catalog=<catalog>][&workgroup=<workgroup>][&output_location=<s3://...>][&session_token=<token>][&scheme=<http|https>]
```

When credentials or `region` are omitted, the standard AWS SDK credential and configuration chain
is used. `catalog` defaults to `AwsDataCatalog`. Specify `workgroup` and/or `output_location`
according to your AWS account's Athena workgroup configuration.

## Examples

```shell
# AWS Athena using the AWS SDK credential chain
rsql --url "athena:///my_database?region=us-east-1&output_location=s3://my-bucket/athena-results/" -- "SELECT 1;"

# AWS Athena using a managed workgroup
rsql --url "athena:///analytics?region=us-east-1&workgroup=analytics-wg" -- "SHOW TABLES;"

# Local Moto emulator endpoint
rsql --url "athena://test:test@127.0.0.1:5000/default?region=us-east-1&scheme=http&output_location=s3://test-bucket/results/"
```
