# Amazon Athena

The `athena` driver connects to Amazon Athena using the official AWS SDK for Rust
(`aws-sdk-athena`).

## URL format

```text
athena://[<access_key_id>:<secret_access_key>@][<host>[:<port>]][/<database>][?<options>]
```

## Options

| Option            | Behavior / default                                                                            |
|-------------------|-----------------------------------------------------------------------------------------------|
| `region`          | AWS region (for example `us-east-1`); falls back to the AWS SDK configuration chain.          |
| `catalog`         | Athena data catalog name; defaults to `AwsDataCatalog`.                                       |
| `database`        | Default database name (also accepted as `/<database>` in the URL path).                       |
| `workgroup`       | Athena workgroup name; uses the AWS account default (`primary`) when omitted.                 |
| `output_location` | S3 output location for query results (for example `s3://my-bucket/athena-results/`).          |
| `session_token`   | AWS temporary session token for URL-provided credentials.                                     |
| `scheme`          | `https` or `http`; sets a custom endpoint URL together with `<host>[:<port>]`.                |

## Examples

```shell
rsql --url 'athena:///my_database?region=us-east-1&output_location=s3://my-bucket/athena-results/' -- 'SELECT 1;'
rsql --url 'athena:///analytics?region=us-east-1&workgroup=analytics-wg' -- 'SHOW TABLES;'
rsql --url 'athena://test:test@127.0.0.1:5000/default?region=us-east-1&scheme=http&output_location=s3://test-bucket/results/'
```

## Usage notes

When credentials or `region` are omitted, the driver falls back to the standard AWS SDK
environment and shared-config credential chain. Queries are submitted via `StartQueryExecution`,
polled until completion, and streamed lazily across `GetQueryResults` pages using `next_token`.
Bound `?` parameters are forwarded through Athena `ExecutionParameters`.

Metadata inspection enumerates data catalogs, databases, tables, views, columns, and partition keys
using Athena's catalog metadata APIs (`ListDataCatalogs`, `ListDatabases`, `ListTableMetadata`).
This driver is available on native targets.
