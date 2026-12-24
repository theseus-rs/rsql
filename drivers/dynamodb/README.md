# `rsql_driver_dynamodb`

[![Documentation](https://docs.rs/rsql_driver_dynamodb/badge.svg)](https://docs.rs/rsql_driver_dynamodb)
[![Code Coverage](https://codecov.io/gh/theseus-rs/rsql/branch/main/graph/badge.svg)](https://codecov.io/gh/theseus-rs/rsql)
[![Latest version](https://img.shields.io/crates/v/rsql_driver_dynamodb.svg)](https://crates.io/crates/rsql_driver_dynamodb)
[![License](https://img.shields.io/crates/l/rsql_driver_dynamodb)](https://github.com/theseus-rs/rsql#license)
[![Semantic Versioning](https://img.shields.io/badge/%E2%9A%99%EF%B8%8F_SemVer-2.0.0-blue)](https://semver.org/spec/v2.0.0.html)

`rsql_driver_dynamodb` connects rsql to Amazon DynamoDB using `aws-sdk-dynamodb` and executes
PartiQL statements.

## Usage

Driver URL format:

```text
dynamodb://[<access_key_id>:<secret_access_key>@][<host>[:<port>]][?region=<region>][&session_token=<token>][&scheme=<http|https>]
```

```shell
rsql --url 'dynamodb://?region=us-east-1' -- 'SELECT * FROM "users";'
rsql --url 'dynamodb://access:secret@localhost:8000?scheme=http&region=us-east-1' -- 'SELECT * FROM "users";'
```

- Endpoint configuration: `<host>[:<port>]` is only used to set a custom endpoint URL when
  `scheme` (`http` or `https`) is provided (default port `443`). When `scheme` is omitted, the AWS
  SDK resolves the DynamoDB endpoint automatically from the configured region or environment.
- Credentials and region: When omitted from the URL, the driver falls back to standard
  [AWS SDK environment variables and configuration](https://docs.aws.amazon.com/sdkref/latest/guide/settings-reference.html#EVarSettings)
  (such as `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_SESSION_TOKEN`, `AWS_REGION`, and
  `AWS_ENDPOINT_URL`).
- PartiQL querying: Statements are executed through DynamoDB's `ExecuteStatement` API using
  PartiQL syntax, supporting `?` positional parameters and automatic pagination.
