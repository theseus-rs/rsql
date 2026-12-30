# `rsql_driver_cassandra`

[![Documentation](https://docs.rs/rsql_driver_cassandra/badge.svg)](https://docs.rs/rsql_driver_cassandra)
[![Code Coverage](https://codecov.io/gh/theseus-rs/rsql/branch/main/graph/badge.svg)](https://codecov.io/gh/theseus-rs/rsql)
[![Latest version](https://img.shields.io/crates/v/rsql_driver_cassandra.svg)](https://crates.io/crates/rsql_driver_cassandra)
[![License](https://img.shields.io/crates/l/rsql_driver_cassandra)](https://github.com/theseus-rs/rsql#license)
[![Semantic Versioning](https://img.shields.io/badge/%E2%9A%99%EF%B8%8F_SemVer-2.0.0-blue)](https://semver.org/spec/v2.0.0.html)

`rsql_driver_cassandra` provides native CQL connectivity for Apache Cassandra. It is a native-only
driver and is enabled by rsql's `driver-cassandra` feature.

## Connection URL

Driver URL format:

```text
cassandra://[<user>:<password>@]<host>[:<port>]/[<keyspace>][?node=<host>[:<port>]][&datacenter=<dc>][&sslmode=<disable|verify-full>][&ssl_ca=<pem-file>][&ssl_cert=<pem-file>&ssl_key=<pem-file>]
```

Port `9042`, plaintext transport, and no selected keyspace are the defaults. Credentials must
contain both a username and password. URL-encode reserved characters in credentials and file paths.

Additional bootstrap nodes can be supplied by repeating `node=<host>[:<port>]`; when the port is
omitted from a `node` entry, it defaults to `9042`. The optional `datacenter` value makes matching
nodes local and preferred by the load-balancing policy.

## Examples

```shell
rsql --url "cassandra://localhost:9042/my_keyspace"
rsql --url "cassandra://user:password@node1/my_keyspace?node=node2:9042&node=node3&datacenter=dc1"
rsql --url "cassandra://user:password@cassandra.example.com/my_keyspace?sslmode=verify-full"
```

## Features

Default status follows this crate's `default` feature, including feature aliases.

| Feature                | Description                                                  | Enabled by default |
|------------------------|--------------------------------------------------------------|--------------------|
| `tls-native-tls`       | Compatibility alias for `tls-rustls-aws-lc-rs`.              | Yes                |
| `tls-rustls-aws-lc-rs` | Use Rustls with the AWS-LC provider for CQL TLS connections. | Yes                |
| `tls-rustls-ring`      | Use Rustls with the `ring` provider for CQL TLS connections. | No                 |
