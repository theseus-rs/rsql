# XML

The `xml` driver reads XML data and queries it with Polars SQL.

## URL format

```text
xml://<file>[?infer_schema_length=<rows>&ignore_errors=<true|false>]
```

## Options

| Option                | Behavior / default                                                           |
|-----------------------|------------------------------------------------------------------------------|
| `infer_schema_length` | Rows used to infer column types; default `100`. Set `0` to examine all rows. |
| `ignore_errors`       | Ignore reader conversion errors when `true`; default `false`.                |

## Examples

```shell
rsql --url 'xml://people.xml' -- 'SELECT * FROM people LIMIT 10;'
rsql --url 'xml://people.xml?infer_schema_length=0'
```

## Usage notes

The driver converts XML elements and attributes into records before loading them.

Use a relative path such as `xml://people.xml` or an absolute path such as `xml:///data/people.xml`.
File paths after `xml://` are passed literally to the filesystem (not percent-decoded);
percent-encode reserved characters in query option values instead.

The file is loaded into an in-memory Polars SQL context. Its table name is the filename before the
first dot: `people.xml` becomes `people`. Use `.tables` and `.describe people` to inspect the
imported data. Query results and session changes do not write back to the source file.
