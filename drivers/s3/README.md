# `rsql_driver_s3`

[![Documentation](https://docs.rs/rsql_driver_s3/badge.svg)](https://docs.rs/rsql_driver_s3)
[![Code Coverage](https://codecov.io/gh/theseus-rs/rsql/branch/main/graph/badge.svg)](https://codecov.io/gh/theseus-rs/rsql)
[![Latest version](https://img.shields.io/crates/v/rsql_driver_s3.svg)](https://crates.io/crates/rsql_driver_s3)
[![License](https://img.shields.io/crates/l/rsql_driver_s3)](https://github.com/theseus-rs/rsql#license)
[![Semantic Versioning](https://img.shields.io/badge/%E2%9A%99%EF%B8%8F_SemVer-2.0.0-blue)](https://semver.org/spec/v2.0.0.html)

`rsql_driver_s3` is a data driver for Amazon S3 and S3-compatible object storage.

## Usage

Driver URL format (standard S3 URI without `scheme`; the host is the bucket name):

```text
s3://[<access_key_id>:<secret_access_key>@]<bucket>/<object>[?region=<region>][&session_token=<token>][&force_path_style=<true|false>]
```

Driver URL format (custom endpoint with `scheme`; the host is the endpoint with default port `443`,
and the first path segment is the bucket name):

```text
s3://[<access_key_id>:<secret_access_key>@]<host>[:<port>]/<bucket>/<object>?scheme=<http|https>[&region=<region>][&session_token=<token>][&force_path_style=<true|false>]
```

```shell
rsql --url 's3://my-bucket/data/users.csv?region=us-east-1' -- 'SELECT * FROM users;'
rsql --url 's3://access:secret@localhost:9000/my-bucket/users.csv?scheme=http&force_path_style=true' -- 'SELECT * FROM users;'
```

- Credentials and region: When omitted from the URL, the driver uses standard
  [AWS SDK environment variables and configuration](https://docs.aws.amazon.com/sdkref/latest/guide/settings-reference.html#EVarSettings)
  (such as `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_SESSION_TOKEN`, `AWS_REGION`, and
  `AWS_ENDPOINT_URL`).
- `force_path_style`: Set to `true` for S3-compatible endpoints that require path-style bucket URLs
  (defaults to `false`).
- File-type detection and delegation: The object is downloaded to a temporary directory. File type
  is detected from the object's `Content-Type` (ignoring generic `text/plain` and
  `application/octet-stream`), falling back to file extension and magic bytes via `file_type`. The
  driver then delegates via `DriverManager::get_by_file_type`, which requires the inner format
  driver (for example, `rsql_driver_csv`) to be registered with `DriverManager`.
- Query parameter forwarding: All URL query parameters are also forwarded to the delegated inner
  driver (for example, `has_header=false` for a CSV object).
