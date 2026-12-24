# ORC

The `orc` driver reads ORC files and exposes their data through SQL.

## URL format

```text
orc://<file>
```

## Options

This driver has no format-specific URL query options. The file supplies its schema.

## Examples

```shell
rsql --url 'orc://people.orc' -- 'SELECT * FROM people LIMIT 10;'
```

## Usage notes

Use a relative path such as `orc://people.orc` or an absolute path such as `orc:///data/people.orc`.
File paths after `orc://` are passed literally to the filesystem (not percent-decoded).

Supported column types are currently limited to primitive Arrow types: `Boolean`, `Int8`, `Int16`,
`Int32`, `Int64`, `UInt8`, `UInt16`, `UInt32`, `UInt64`, `Float32`, `Float64`, and `String`
(`Utf8`). Files containing unsupported column types (such as nested structs, lists, maps, or
decimal/temporal Arrow arrays) return an unsupported data type error.

The file is loaded into an in-memory Polars SQL context. Its table name is the filename before the
first dot: `people.orc` becomes `people`. Use `.tables` and `.describe people` to inspect the
imported data. Query results and session changes do not write back to the source file.
