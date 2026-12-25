# `rsql_driver_test_utils`

[![Documentation](https://docs.rs/rsql_driver_test_utils/badge.svg)](https://docs.rs/rsql_driver_test_utils)
[![Code Coverage](https://codecov.io/gh/theseus-rs/rsql/branch/main/graph/badge.svg)](https://codecov.io/gh/theseus-rs/rsql)
[![Latest version](https://img.shields.io/crates/v/rsql_driver_test_utils.svg)](https://crates.io/crates/rsql_driver_test_utils)
[![License](https://img.shields.io/crates/l/rsql_driver_test_utils)](https://github.com/theseus-rs/rsql#license)
[![Semantic Versioning](https://img.shields.io/badge/%E2%9A%99%EF%B8%8F_SemVer-2.0.0-blue)](https://semver.org/spec/v2.0.0.html)

`rsql_driver_test_utils` contains utilities for testing the rsql drivers.

## Helpers

- `dataset_url(scheme, file_name)`: Builds a `<scheme>://<path>` driver URL pointing to a fixture
  file under the workspace `datasets/` directory, normalizing path separators across platforms.
