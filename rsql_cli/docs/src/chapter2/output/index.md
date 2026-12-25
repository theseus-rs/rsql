# output

The `.output` command redirects the output of `rsql` commands and query results to a file or the
system clipboard instead of stdout (the console). Writing to a file creates the file or
**overwrites (truncates)** any existing contents.

## Usage

```text
.output [filename|clipboard]
```

## When to use

- Use `.output output.txt` to save query results to a file for later analysis or sharing.
- Use `.output clipboard` to copy results directly to your system clipboard (supported platforms
  only; the `clipboard` keyword is localized to the active locale).
- Use `.output` with no arguments to reset output back to the console (`stdout`).

## Examples

Redirect output to the system clipboard:

```text
.output clipboard
```

Redirect output to a file named `output.txt` (overwrites any existing file):

```text
.output output.txt
```

Reset output to the console:

```text
.output
```

## Troubleshooting

- Existing files are truncated when opened with `.output <filename>`. Choose a new filename if you
  want to preserve prior results.
- If `clipboard` is not recognized, check your active `.locale`—the `clipboard` keyword is
  localized along with command names. Also verify your platform/environment supports clipboard
  access (clipboard output is not available in headless Linux environments without a display server
  or on WebAssembly).
- If a file cannot be written, check directory permissions and available disk space.

## Related

- For duplicating output to both stdout and a file or clipboard, see [tee](../tee/index.md).
- For changing output format, see [format](../format/index.md).
