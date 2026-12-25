# read

The `.read` command reads a local file and executes its contents in the current session. The file
can contain both **SQL statements** (multi-line statements should end with a semicolon `;`) and
**dot-commands** (such as `.bail`, `.format`, `.output`, or `.locale`).

## Usage

```text
.read <filename>
```

## When to use

- Use `.read` during an interactive session to load schema DDL, seed data, or reusable reporting
  queries from a file.
- Use `.read` inside another script to compose modular SQL and CLI workflows.

## Examples

Read and execute SQL statements and dot-commands from `commands.sql`:

```text
.read commands.sql
```

Execute a script using a path with spaces (wrap the path in quotes):

```text
.read "scripts/daily report.sql"
```

## Troubleshooting

- A filename is required; calling `.read` without an argument returns an error.
- If `rsql` cannot open the file, check that the path is correct relative to the current working
  directory and that the file is readable.
- Multi-line SQL statements in the file must be terminated with `;` so `rsql` knows where each
  statement ends.
- Enable `.bail on` inside the file if you want execution to stop on the first error.

## Related

- See `-f` / `--file` in [CLI Options & Environment Variables](../../chapter1/cli-options.md) for
  running a script directly from the command line.
- See [Interactive REPL & Scripting](../../chapter1/repl-and-scripting.md),
  [bail](../bail/index.md), and [echo](../echo/index.md).
