# Interactive REPL & Scripting

`rsql` works both as an interactive SQL shell (REPL) and as a non-interactive script runner for
shell pipelines and automation.

## Interactive REPL

Launch the REPL by running `rsql` without `-f`/`--file` or `-- <COMMANDS>...`:

```shell
rsql --url "duckdb://analytics.duckdb"
```

### Key Bindings (`emacs` vs `vi`)

The REPL editor is powered by `rustyline` and supports two editing modes configured via
`shell.edit_mode` in [`rsql.toml`](../appendix/rsql-toml.md):

- **`emacs` *(default)*:** Standard Readline/Emacs shortcuts (`Ctrl-A`/`Ctrl-E` start/end of line,
  `Ctrl-R` reverse history search, `Ctrl-W`/`Ctrl-U`/`Ctrl-K` kill word/line, `Up`/`Down` history
  navigation).
- **`vi`:** Vi modal editing (`Esc` for normal mode, `i`/`a` for insert mode, `h`/`j`/`k`/`l`
  navigation, `/` history search).

Pressing `Ctrl-C` interrupts the prompt and exits the REPL cleanly with exit code `0`. You can also
exit with [`.quit`](../chapter2/quit/index.md) or [`.exit`](../chapter2/exit/index.md).

### Command History & Inline Hints

When history is enabled (`shell.history.enabled = true` in `rsql.toml`, toggleable with
[`.history`](../chapter2/history/index.md)):

- Commands are saved to `~/.rsql/rsql.history` (or `%USERPROFILE%\.rsql\rsql.history` on Windows).
- Up to `shell.history.limit` entries are retained (default `1000`; `0` for unlimited), and
  duplicate entries are ignored when `shell.history.ignore_dups = true`.
- **Inline history hints:** As you type, `rsql` displays grayed-out inline suggestions from matching
  entries in your command history. Press `Right Arrow` or `Ctrl-E` (in Emacs mode) to accept a hint.

### Tab Completion & Smart SQL Completions

`rsql` uses **circular completion**: pressing `Tab` inserts the first matching candidate and
pressing `Tab` repeatedly cycles through all matches.

When smart completions are enabled (`.completions on`, the default):

- Completions are context-aware based on the SQL tokens before your cursor and metadata fetched from
  the active connection.
- Suggestions cover **SQL keywords**, **schemas**, **tables**, **table aliases**, and **column
  names** (including alias-qualified columns like `u.email` after `FROM users AS u`).
- Dot-commands are not tab-completed, though unique prefixes work directly when executing commands
  (for example, `.desc` for `.describe`, `.q` for `.quit`).

When smart completions are turned off (`.completions off`), pressing `Tab` falls back to static SQL
keyword completion without querying schema metadata.

### Custom Command Identifier

By default, CLI commands start with `.` (for example, `.tables`, `.format json`, `.quit`). You can
change this prefix to any string—such as `\`, `:`, `/`, or even a multi-character prefix like
`!!`—using `global.command_identifier` in [`rsql.toml`](../appendix/rsql-toml.md):

```toml
[global]
command_identifier = "\\"
```

With that setting, commands are invoked as `\tables`, `\format json`, and `\quit`.

## Non-Interactive Scripting & Automation

`rsql` provides three ways to execute commands non-interactively without starting the REPL.

### 1. Execute a Script File (`-f` / `--file`)

A script file can freely mix dot-commands and SQL statements. Multi-line SQL statements must end
with a semicolon (`;`):

```sql
-- report.sql
.bail on
.format csv
.footer off
SELECT id, name, email
FROM users
WHERE active = true
ORDER BY id;
```

Run the script:

```shell
rsql -u "postgresql://user:pass@localhost/app" -f report.sql > active_users.csv
```

You can also execute a script from inside an interactive session or another script using
[`.read`](../chapter2/read/index.md).

### 2. Read from Standard Input (`-f -`)

Pass `-f -` to pipe SQL and dot-commands into `rsql` via stdin or a shell heredoc:

```shell
rsql -u "duckdb://" --format json --footer false -f - <<'EOF'
.bail on
CREATE TABLE metrics (name VARCHAR, value DOUBLE);
INSERT INTO metrics VALUES ('latency_ms', 12.4), ('error_rate', 0.01);
SELECT * FROM metrics;
EOF
```

### 3. Pass Sequential Commands on the CLI (`-- <COMMANDS>...`)

Place one or more commands and SQL statements after `--`. Each argument is executed in order:

```shell
rsql -u "csv://people.csv" -- ".bail on" ".format jsonl" ".footer off" "SELECT * FROM people LIMIT 5;"
```

### Error Handling & Exit Codes

- **Continue vs. fail fast:** In interactive REPL sessions, `rsql` prints errors to `stderr` and
  continues by default. In non-interactive runs (`-f`/`--file` or `-- <COMMANDS>...`) and in
  [agent mode](./llm-agents.md), `--bail` defaults to `true` so `rsql` exits immediately with
  status code `1` on the first error. Pass `--bail false` (or use [`.bail off`](../chapter2/bail/index.md))
  if you want a script to continue past errors.
- **Structured errors in agent mode:** When agent mode is active, execution errors are written to
  `stderr` as single-line JSON (`{"error":"..."}`).
- **Custom exit codes:** Use [`.exit <code>`](../chapter2/exit/index.md) (for example, `.exit 0`
  or `.exit 2`) to terminate execution and return a specific status code to the calling shell or CI
  pipeline.

### Redirecting Output (`.output` and `.tee`)

- [`.output <file>`](../chapter2/output/index.md) redirects all subsequent output to `<file>`.
- [`.tee <file>`](../chapter2/tee/index.md) writes output to both the console (`stdout`) and
  `<file>`.
- Calling `.output` or `.tee` with no arguments resets output back to the console.
- **Warning:** Writing to a file **overwrites (truncates)** any existing file contents rather than
  appending.
- Combine `.echo on` or `.echo prompt` with `.output` or `.tee` to produce reproducible session
  transcripts.

### Running External Commands (`.system`)

Use [`.system <command> [args]`](../chapter2/system/index.md) to run an external program from a
session or script and capture its output into the current output destination:

```text
.system ls -la
```

`.system` executes the program directly (not through a system shell). To use shell features such as
pipes, redirection, globs, or shell builtins, invoke a shell explicitly:

```text
.system sh -c "ls -1 *.csv | sort"
```

`.system` is automatically disabled in [agent mode](./llm-agents.md) and when `--sql-only` is
enabled.

## Related

- [Using rsql with LLM Agents](./llm-agents.md)
- [CLI Options & Environment Variables](./cli-options.md)
- [Output Formats & Themes](./formats-and-themes.md)
- [Commands Reference](../chapter2/index.md)
- [Configuration File (rsql.toml)](../appendix/rsql-toml.md)
