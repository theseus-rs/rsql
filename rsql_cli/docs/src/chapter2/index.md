# Commands

Commands are the primary way to interact with the `rsql` CLI outside of SQL statements. A command is
a single word preceded by the command identifier (by default `.`, such as `.help`).

- **Localized names:** Command names and certain keywords (such as `on`/`off` and `clipboard`) are
  localized for all 114 supported languages.
- **Case sensitivity:** Command names are case-sensitive in the active locale.
- **Unique prefixes:** A shortened prefix can be used as long as it uniquely matches one command
  (for example, `.desc` for `.describe`, or `.q` for `.quit`).
- **Configurable prefix:** The leading command identifier defaults to `.` and can be changed with
  `global.command_identifier` in [`rsql.toml`](../appendix/rsql-toml.md) (for example, `\`, `:`,
  `/`, or `!!`).

## Command Reference

| Command | Arguments | Description |
|---------|-----------|-------------|
| [`.bail`](./bail/index.md) | `[on\|off]` | Stop execution immediately on the first error. |
| [`.catalogs`](./catalogs/index.md) | — | List catalogs in the connected data source. |
| [`.changes`](./changes/index.md) | `[on\|off]` | Toggle display of rows affected by write statements. |
| [`.clear`](./clear/index.md) | — | Clear the terminal screen. |
| [`.color`](./color/index.md) | `[on\|off]` | Toggle colorized terminal output. |
| [`.completions`](./completions/index.md) | `[on\|off]` | Toggle schema-aware smart SQL completions. |
| [`.describe`](./describe/index.md) | `<table\|view>` | Describe columns, indexes, and keys of a table or view. |
| [`.drivers`](./drivers/index.md) | — | List data drivers available in this build. |
| [`.echo`](./echo/index.md) | `[on\|prompt\|off]` | Toggle echoing executed commands (optionally with prompt). |
| [`.exit`](./exit/index.md) | `[code]` | Exit the CLI with an optional status code (default `0`). |
| [`.footer`](./footer/index.md) | `[on\|off]` | Toggle the summary footer after query results. |
| [`.foreign`](./foreign/index.md) | `[table]` | Display foreign keys for all tables or a specific table. |
| [`.format`](./format/index.md) | `[format]` | Display or change the result output format. |
| [`.header`](./header/index.md) | `[on\|off]` | Toggle column headers in query results. |
| [`.help`](./help/index.md) | — | Display built-in commands and usage. |
| [`.history`](./history/index.md) | `[on\|off]` | Display command history or toggle history tracking. |
| [`.indexes`](./indexes/index.md) | `[table]` | Display indexes for all tables or a specific table. |
| [`.limit`](./limit/index.md) | `[rows]` | Display or set the maximum number of rows returned (`0` = unlimited). |
| [`.locale`](./locale/index.md) | `[locale]` | Display or change the CLI locale. |
| [`.output`](./output/index.md) | `[filename\|clipboard]` | Redirect output to a file, the clipboard, or back to stdout. |
| [`.primary`](./primary/index.md) | `[table]` | Display primary keys for all tables or a specific table. |
| [`.print`](./print/index.md) | `[string...]` | Print one or more strings (or a blank line) to the current output. |
| [`.profile`](./profile/index.md) | `<table\|view> [top_k]` | Profile column statistics and top values for a table or view. |
| [`.quit`](./quit/index.md) | — | Exit the CLI with status code `0`. |
| [`.read`](./read/index.md) | `<filename>` | Read and execute SQL statements and dot-commands from a file. |
| [`.rows`](./rows/index.md) | `[on\|off]` | Toggle display of row counts returned by queries. |
| [`.sample`](./sample/index.md) | `<table\|view> [limit]` | Display sample rows from a table or view. |
| [`.schema`](./schema/index.md) | `[table\|view] [--json\|--ddl]` | Export schema metadata as JSON or SQL DDL. |
| [`.schemas`](./schemas/index.md) | — | List schemas in the current catalog. |
| [`.sleep`](./sleep/index.md) | `[seconds]` | Pause execution for a number of seconds (default `1`). |
| [`.system`](./system/index.md) | `<command> [args]` | Execute an operating system command directly. |
| [`.tables`](./tables/index.md) | — | List tables in the current schema. |
| [`.tee`](./tee/index.md) | `[filename\|clipboard]` | Duplicate output to stdout and a file or the clipboard. |
| [`.timer`](./timer/index.md) | `[on\|off]` | Toggle display of query execution time. |
| [`.views`](./views/index.md) | — | List views in the current schema. |

## Demonstration

<video width="640" height="480" controls>
  <source src="./demo.webm" type="video/webm">
  Your browser does not support the video tag.
</video>
