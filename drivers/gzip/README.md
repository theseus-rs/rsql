# `rsql_driver_gzip`

[![Documentation](https://docs.rs/rsql_driver_gzip/badge.svg)](https://docs.rs/rsql_driver_gzip)
[![Code Coverage](https://codecov.io/gh/theseus-rs/rsql/branch/main/graph/badge.svg)](https://codecov.io/gh/theseus-rs/rsql)
[![Latest version](https://img.shields.io/crates/v/rsql_driver_gzip.svg)](https://crates.io/crates/rsql_driver_gzip)
[![License](https://img.shields.io/crates/l/rsql_driver_gzip)](https://github.com/theseus-rs/rsql#license)
[![Semantic Versioning](https://img.shields.io/badge/%E2%9A%99%EF%B8%8F_SemVer-2.0.0-blue)](https://semver.org/spec/v2.0.0.html)

`rsql_driver_gzip` is a Gzip decompression driver.

## Usage

Driver URL format:

```text
gzip://<file>[?<options>]
```

```shell
rsql --url 'gzip://users.csv.gz?has_header=true' -- 'SELECT * FROM users;'
```

The driver decompresses the `.gz` file into a temporary directory (stripping the `.gz` extension),
detects the decompressed file type using `file_type`, and delegates to the matching driver via
`DriverManager::get_by_file_type`. The inner format driver (for example, `rsql_driver_csv`) must be
registered with `DriverManager`. Any URL query parameters are forwarded to the delegated driver.
