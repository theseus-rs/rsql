# YAML

The `yaml` driver reads YAML data and queries it with Polars SQL.

## URL format

```text
yaml://<file>[?infer_schema_length=<rows>&ignore_errors=<true|false>]
```

## Options

| Option                | Behavior / default                                                           |
|-----------------------|------------------------------------------------------------------------------|
| `infer_schema_length` | Rows used to infer column types; default `100`. Set `0` to examine all rows. |
| `ignore_errors`       | Ignore reader conversion errors when `true`; default `false`.                |

## Examples

```shell
rsql --url 'yaml://people.yaml' -- 'SELECT * FROM people LIMIT 10;'
rsql --url 'yaml://people.yaml?infer_schema_length=0'
```

## Usage notes

The driver converts YAML data into JSON records before loading them.

Use a relative path such as `yaml://people.yaml` or an absolute path such as
`yaml:///data/people.yaml`. File paths after `yaml://` are passed literally to the filesystem (not
percent-decoded); percent-encode reserved characters in query option values instead.

The file is loaded into an in-memory Polars SQL context. Its table name is the filename before the
first dot: `people.yaml` becomes `people`. Use `.tables` and `.describe people` to inspect the
imported data. Query results and session changes do not write back to the source file.
