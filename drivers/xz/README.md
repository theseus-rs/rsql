# `rsql_driver_xz`

[![Documentation](https://docs.rs/rsql_driver_xz/badge.svg)](https://docs.rs/rsql_driver_xz)
[![Code Coverage](https://codecov.io/gh/theseus-rs/rsql/branch/main/graph/badge.svg)](https://codecov.io/gh/theseus-rs/rsql)
[![Latest version](https://img.shields.io/crates/v/rsql_driver_xz.svg)](https://crates.io/crates/rsql_driver_xz)
[![License](https://img.shields.io/crates/l/rsql_driver_xz)](https://github.com/theseus-rs/rsql#license)
[![Semantic Versioning](https://img.shields.io/badge/%E2%9A%99%EF%B8%8F_SemVer-2.0.0-blue)](https://semver.org/spec/v2.0.0.html)

`rsql_driver_xz` is an XZ decompression driver.

## Usage

Driver URL format:

```text
xz://<file>[?<options>]
```

```shell
rsql --url 'xz://users.csv.xz?has_header=true' -- 'SELECT * FROM users;'
```

The driver decompresses the `.xz` file into a temporary directory (stripping the `.xz` extension),
detects the decompressed file type using `file_type`, and delegates to the matching driver via
`DriverManager::get_by_file_type`. The inner format driver (for example, `rsql_driver_csv`) must be
registered with `DriverManager`. Any URL query parameters are forwarded to the delegated driver.
