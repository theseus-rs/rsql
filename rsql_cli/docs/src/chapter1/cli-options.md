# CLI Options & Environment Variables

`rsql` can be configured through command-line flags, environment variables, `.env` files, and the
[`rsql.toml`](../appendix/rsql-toml.md) configuration file.

## Synopsis

```shell
rsql [OPTIONS] [-- <COMMANDS>...]
```

When neither `--file` nor `-- <COMMANDS>...` is provided, `rsql` starts an interactive REPL
session.

## Command-Line Options

| Flag | Environment Variable | Default | Description |
|------|----------------------|---------|-------------|
| `-p`, `--profile <NAME>` | `RSQL_PROFILE` | *(none)* | Connect using a named profile from `profiles.toml` / `rsql.toml` (loading secrets from the OS keystore). |
| `-u`, `--url <URL>` | `DATABASE_URL` | `rusqlite://` | Connection URL for the target database, file, or remote resource. |
| `-f`, `--file <FILE>` | — | *(none)* | Path to a script file of SQL statements and dot-commands, or `-` to read from standard input (`stdin`). |
| `-- <COMMANDS>...` | — | *(none)* | Sequential list of SQL statements and/or dot-commands to execute non-interactively (one per argument). |
| `--format <FORMAT>` | `RSQL_RESULTS_FORMAT` | `psql` | Output format (`ascii`, `columnar`, `csv`, `expanded`, `html`, `json`, `jsonl`, `markdown`, `plain`, `psql`, `sqlite`, `tsv`, `unicode`, `xml`, `yaml`). |
| `--header <BOOL>` | `RSQL_RESULTS_HEADER` | `true` | Show (`true`) or hide (`false`) column headers in query results. |
| `--footer <BOOL>` | `RSQL_RESULTS_FOOTER` | `true` | Show (`true`) or hide (`false`) the result summary footer (row count and elapsed time). |
| `--timer <BOOL>` | `RSQL_RESULTS_TIMER` | `true` | Show (`true`) or hide (`false`) query execution time in the footer. |
| `--rows <BOOL>` | `RSQL_RESULTS_ROWS` | `true` | Show (`true`) or hide (`false`) the number of rows returned by queries. |
| `--changes <BOOL>` | `RSQL_RESULTS_CHANGES` | `true` | Show (`true`) or hide (`false`) the number of rows affected by statements (`INSERT`, `UPDATE`, `DELETE`). |
| `--limit <USIZE>` | `RSQL_RESULTS_LIMIT` | `100` | Maximum number of rows to display per query (`0` means no limit). |
| `--max-cell-bytes <USIZE>` | `RSQL_RESULTS_MAX_CELL_BYTES` | `0` (`4096` in agent mode) | Maximum byte length for individual cell values before truncation (`0` disables truncation). |
| `--bail [BOOL]` | `RSQL_GLOBAL_BAIL_ON_ERROR` | `false` (`true` when non-interactive or in agent mode) | Exit immediately with a non-zero exit code on the first error. |
| `--read-only [BOOL]` | `RSQL_GLOBAL_READ_ONLY` | `false` | Restrict execution to read-only SQL statements (blocks DML, DDL, write CTEs, locking queries, `COPY`, `ATTACH`, and multi-statement writes). |
| `--sql-only [BOOL]` | `RSQL_GLOBAL_SQL_ONLY` | `false` | Disable REPL dot-commands (including `.system`, `.output`, `.tee`, and `.read`) so only SQL statements can run. |
| `--timeout <DURATION>` | `RSQL_GLOBAL_TIMEOUT` | *(none)* | Per-statement execution timeout (e.g., `30s`, `500ms`, `2m`, or `0` to disable). |
| `--agent <MODE>` | `RSQL_AGENT` | `auto` | Override AI coding agent detection: `auto`, `yes`, or `no`. |
| `--color <MODE>` | `COLOR` | `auto` | Color output mode: `auto`, `always`, or `never`. Overrides `global.color` in `rsql.toml`. |
| `--disable-update-check` | `DISABLE_UPDATE_CHECK` | `false` | Disable the weekly interactive update check (`axoupdater`). |
| `--version` | — | — | Print the full `rsql` version (including OS and CPU architecture) and exit with status `0`. |
| `-h`, `--help` | — | — | Display CLI usage information and exit. |

### Option Notes

- **Boolean flags (`--header`, `--footer`, `--timer`, `--rows`, `--changes`):** Take an explicit
  boolean value (`true` or `false`), for example `--footer false` or `--header=false`.
- **`--agent` auto-detection:** When `--agent` is set to `auto` (the default), `rsql` checks
  standard AI coding agent environment variables (such as `AI_AGENT`, `CLAUDECODE`, `CLAUDE_CODE`,
  `CODEX_SANDBOX`, `CODEX_CI`, `CODEX_THREAD_ID`, `CURSOR_TRACE_ID`, `CURSOR_AGENT`,
  `CURSOR_EXTENSION_HOST_ROLE=agent-exec`, `GEMINI_CLI`, `ANTIGRAVITY_AGENT`, `AUGMENT_AGENT`,
  `OPENCODE=1`, `OPENCODE_CLIENT`, `REPL_ID`, `COPILOT_CLI`, `COPILOT_AGENT_SESSION_ID`) and the
  `/opt/.devin` marker path. When an agent is detected (or `--agent yes` is passed), `rsql`
  defaults output formatting to `json` (unless `--format` is explicitly set or `--version`/`--help`
  is requested), disables ANSI color under `--color auto`, disables plain-text footers under
  `--footer`, enables `--bail`, disables `.system`, sets a `4096`-byte default cell truncation cap
  (unless `--max-cell-bytes` is explicitly set), emits structured JSON errors to `stderr`, and
  suppresses the interactive welcome banner and update check. Pass `--agent no` to disable agent
  mode. See [Using rsql with LLM Agents](./llm-agents.md) for a complete guide to agent detection,
  guardrails, and token-efficient workflows.
- **`--color` precedence:** Because `--color` defaults to `auto`, it always overrides `global.color`
  in `rsql.toml` when invoking the `rsql` CLI:
  - `auto` (default): enables color when stdout supports color (e.g., an interactive terminal) and
    disables it when redirected or piped.
  - `always`: forces ANSI color output even when piped.
  - `never`: disables ANSI color output completely.
- **`--file` vs `-- <COMMANDS>...`:** If both `-f`/`--file` and trailing `-- <COMMANDS>...` are
  supplied, `-f`/`--file` takes precedence and the trailing commands are ignored.
- **Reading from stdin:** Pass `-f -` (or `--file -`) to read SQL and dot-commands from standard
  input.

## Named Profiles & OS Keystore

Manage named connection profiles with `rsql profile`:

```shell
# Add a read-only profile (embedded password is moved into the OS keystore automatically)
rsql profile add analytics --url "postgresql://ro:secret@db.example.com:5432/bi" --read-only --timeout 30s

# Connect using the profile without exposing credentials on the command line
rsql --profile analytics -- "SELECT COUNT(*) FROM events;"

# List, inspect, rotate secrets, or remove profiles
rsql profile list
rsql profile show analytics
rsql profile set-secret analytics --secret-stdin < secret.txt
rsql profile delete-secret analytics
rsql profile remove analytics
```

Secrets are stored in the platform OS keystore (macOS Keychain, Windows Credential Manager, or
Linux Secret Service) and replaced with `${secret}` in `~/.rsql/profiles.toml`.

## Examples

Run a single query formatted as JSON without a footer so it can be piped to `jq`:

```shell
rsql -u "csv://people.csv" --format json --footer false -- "SELECT * FROM people;" | jq '.[0]'
```

Run a script file with no row limit and no ANSI color:

```shell
rsql -u "postgresql://user:pass@localhost/app" -f report.sql --limit 0 --color never
```

Pipe SQL into `rsql` via stdin:

```shell
echo "SELECT 1 AS a, 2 AS b;" | rsql --format csv --footer false -f -
```

## `.env` File Loading

On startup, `rsql` automatically loads environment variables from a `.env` file (via `dotenvy`),
searching the current working directory and walking up parent directories. Variables already set in
your process environment take precedence over entries in `.env`.

Example `.env`:

```dotenv
DATABASE_URL=postgresql://postgres:secret@localhost:5432/myapp
COLOR=auto
DISABLE_UPDATE_CHECK=true
RSQL_RESULTS_FORMAT=unicode
RSQL_RESULTS_LIMIT=250
```

## `RSQL_*` Configuration Environment Variables

Any setting from [`rsql.toml`](../appendix/rsql-toml.md) can also be overridden with an environment
variable prefixed with `RSQL_`, using `_` as the section separator.

Common examples:

| Environment Variable | Corresponding `rsql.toml` Key | Example Value |
|----------------------|-------------------------------|---------------|
| `RSQL_GLOBAL_LOCALE` | `[global] locale` | `de` |
| `RSQL_GLOBAL_BAIL_ON_ERROR` | `[global] bail_on_error` | `true` |
| `RSQL_GLOBAL_READ_ONLY` | `[global] read_only` | `true` |
| `RSQL_GLOBAL_SQL_ONLY` | `[global] sql_only` | `true` |
| `RSQL_GLOBAL_TIMEOUT` | `[global] timeout` | `30s` |
| `RSQL_GLOBAL_ECHO` | `[global] echo` | `true`, `prompt`, `false` |
| `RSQL_LOG_LEVEL` | `[log] level` | `debug`, `info`, `off` |
| `RSQL_LOG_ROTATION` | `[log] rotation` | `daily`, `hourly`, `never` |
| `RSQL_SHELL_THEME` | `[shell] theme` | `Solarized (dark)` |
| `RSQL_SHELL_HISTORY_ENABLED` | `[shell] history.enabled` | `false` |
| `RSQL_SHELL_HISTORY_LIMIT` | `[shell] history.limit` | `5000` |
| `RSQL_SHELL_SMART_COMPLETIONS` | `[shell] smart.completions` | `true` |
| `RSQL_RESULTS_FORMAT` | `[results] format` | `markdown` |
| `RSQL_RESULTS_HEADER` | `[results] header` | `true` |
| `RSQL_RESULTS_FOOTER` | `[results] footer` | `false` |
| `RSQL_RESULTS_ROWS` | `[results] rows` | `true` |
| `RSQL_RESULTS_CHANGES` | `[results] changes` | `true` |
| `RSQL_RESULTS_TIMER` | `[results] timer` | `false` |
| `RSQL_RESULTS_LIMIT` | `[results] limit` | `0` |
| `RSQL_RESULTS_MAX_CELL_BYTES` | `[results] max_cell_bytes` | `4096` |

## Configuration Precedence

Settings are resolved in the following order (later sources override earlier ones):

1. Built-in default configuration
2. `~/.rsql/rsql.toml` (or `%USERPROFILE%\.rsql\rsql.toml` on Windows)
3. `RSQL_*` configuration environment variables (from the environment or `.env`)
4. Agent-mode and non-interactive defaults when active (`format = "json"`, `footer = false`,
   `bail_on_error = true`, `max_cell_bytes = 4096` when otherwise `0`, and no color under
   `--color auto`), unless overridden by a profile or CLI flag
5. Named profile settings (`--profile` / `RSQL_PROFILE`, loaded from `rsql.toml` and
   `profiles.toml`, with `profiles.toml` taking precedence)
6. Explicit CLI flags and flag-bound environment variables (`DATABASE_URL`, `COLOR`, `RSQL_AGENT`,
   `RSQL_PROFILE`, `RSQL_GLOBAL_BAIL_ON_ERROR`, `RSQL_GLOBAL_READ_ONLY`, `RSQL_GLOBAL_SQL_ONLY`,
   `RSQL_GLOBAL_TIMEOUT`, `RSQL_RESULTS_MAX_CELL_BYTES`, `DISABLE_UPDATE_CHECK`)
7. Interactive dot-commands executed during the session (such as `.format`, `.limit`, `.color`,
   `.footer`)

## Related

- [Using rsql with LLM Agents](./llm-agents.md)
- [Configuration File (rsql.toml)](../appendix/rsql-toml.md)
- [Output Formats & Themes](./formats-and-themes.md)
- [Interactive REPL & Scripting](./repl-and-scripting.md)
