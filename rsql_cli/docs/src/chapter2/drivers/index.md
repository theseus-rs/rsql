# drivers

The `.drivers` command lists all data drivers registered and available in your current `rsql` build.
Each listed identifier corresponds to a URL scheme you can pass to `--url` (such as `postgresql://`,
`duckdb://`, `parquet://`, or `s3://`).

## Usage

```text
.drivers
```

## When to use

- Use `.drivers` to check which database, file, transport, and compression drivers are compiled into
  your `rsql` binary.
- Helpful when verifying custom Cargo feature builds or finding the exact scheme name for a data
  source.

## Examples

List all available drivers:

```text
.drivers
```

## Troubleshooting

- If an expected driver is missing, you may be running a custom build compiled without that driver's
  Cargo feature enabled. Official release binaries enable all drivers.
- For connection URL syntax, options, and defaults for each driver, see the
  [Drivers chapter](../../chapter3/index.md).

## Related

- [Drivers chapter](../../chapter3/index.md) for URL formats, options, and examples for every driver.
- [First Query](../../chapter1/first-query.md) for quick connection examples.

## Demonstration

<video width="640" height="480" controls>
  <source src="./demo.webm" type="video/webm">
  Your browser does not support the video tag.
</video>
