# tee

The `.tee` command duplicates the output of `rsql` commands and query results to both the console
(`stdout`) and either a file or the system clipboard. Writing to a file creates the file or
**overwrites (truncates)** any existing contents.

## Usage

```text
.tee [filename|clipboard]
```

## When to use

- Use `.tee output.txt` to save results to a file while also viewing them in the console.
- Use `.tee clipboard` to copy results to your clipboard while still displaying them in the console
  (supported platforms only; the `clipboard` keyword is localized to the active locale).
- Use `.tee` with no arguments to reset output back to the console only.

## Examples

Duplicate output to the system clipboard and the console:

```text
.tee clipboard
```

Duplicate output to a file named `output.txt` (overwrites any existing file) and the console:

```text
.tee output.txt
```

Reset output to the console only:

```text
.tee
```

## Troubleshooting

- Existing files are truncated when opened with `.tee <filename>`. Choose a new filename if you want
  to preserve prior output.
- If `clipboard` is not recognized, check your active `.locale`—the `clipboard` keyword is
  localized along with command names. Also verify your platform/environment supports clipboard
  access.
- If a file cannot be written, check directory permissions and available disk space.

## Related

- For output redirection without console duplication, see [output](../output/index.md).
- For changing output format, see [format](../format/index.md).
