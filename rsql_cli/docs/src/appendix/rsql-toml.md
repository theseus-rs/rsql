# Configuration File (rsql.toml)

A default [rsql.toml](#example-rsqltoml) file is created on startup if one does not already exist.
This file configures the behavior of the `rsql` CLI and uses the [TOML](https://toml.io/en/) format.

## Configuration Directory & Files

`rsql` stores its configuration and runtime state in a hidden `.rsql` directory in your home
directory (falling back to the current working directory if the home directory cannot be
determined):

- **Unix-like systems (Linux / macOS):** `$HOME/.rsql/`
- **Windows:** `%USERPROFILE%\.rsql\`

| File / Directory | Purpose |
|------------------|---------|
| `rsql.toml` | Persistent CLI configuration file (may also define `[profiles.<name>]` sections). |
| `profiles.toml` | CLI-managed named connection profiles created via `rsql profile` (secrets stored in OS keystore). |
| `rsql.history` | Interactive REPL command history (when `shell.history.enabled = true`). |
| `logs/` | Rolling diagnostic log files (filename prefix `rsql`, controlled by `[log]`). |
| `last_update_check` | RFC 3339 timestamp of the last weekly interactive update check (`axoupdater`). |

## Why use rsql.toml?

The configuration file allows you to customize `rsql`'s behavior, appearance, and output defaults to
fit your workflow. Use it to set defaults for output format, locale, logging, themes, key bindings,
and result limits.

For per-invocation overrides, `rsql` also automatically loads `.env` files (`dotenvy`), supports
`RSQL_*` environment variables (for example, `RSQL_RESULTS_FORMAT=json`, `RSQL_LOG_LEVEL=debug`,
`RSQL_GLOBAL_LOCALE=de`), and accepts CLI flags. See
[CLI Options & Environment Variables](../chapter1/cli-options.md) for the complete precedence order.

## Configuration Options Summary

| Section     | Option              | Default                                  | Possible Values / Description |
|-------------|---------------------|------------------------------------------|-------------------------------|
| `[global]`  | locale              | *(system locale, fallback `"en"`)*       | Any supported locale (see [Supported Locales](./supported-locales.md)). Auto-detects the system locale when unset. |
| `[global]`  | bail_on_error       | `false`                                  | `true`, `false` |
| `[global]`  | read_only           | `false`                                  | `true`, `false` (restricts execution to read-only SQL statements) |
| `[global]`  | sql_only            | `false`                                  | `true`, `false` (disables REPL dot-commands) |
| `[global]`  | timeout             | *(unset)*                                | Per-statement timeout duration (e.g., `"30s"`, `"500ms"`, `"2m"`) |
| `[global]`  | color               | `true`                                   | `true`, `false`. Note: the CLI `--color` option defaults to `auto` and overrides this setting when running `rsql`. |
| `[global]`  | command_identifier  | `"."`                                    | Any string (e.g., `"."`, `"\\"`, `":"`, `"/"`, `"!!"`) |
| `[global]`  | echo                | `false`                                  | `true`, `false`, `"prompt"` |
| `[log]`     | level               | `"info"`                                 | `"off"`, `"error"`, `"warn"`, `"info"`, `"debug"`, `"trace"` |
| `[log]`     | rotation            | `"daily"`                                | `"minutely"`, `"hourly"`, `"daily"`, `"never"` |
| `[shell]`   | edit_mode           | `"emacs"`                                | `"emacs"`, `"vi"` |
| `[shell]`   | history.enabled     | `true`                                   | `true`, `false` |
| `[shell]`   | history.ignore_dups | `true`                                   | `true` (ignore duplicates), `false` (save duplicates) |
| `[shell]`   | history.limit       | `1000`                                   | `0` (no limit), or any positive integer |
| `[shell]`   | smart.completions   | `true`                                   | `true`, `false` |
| `[shell]`   | theme.light         | `"Solarized (light)"`                    | Any built-in theme (see [Themes](#themes)) |
| `[shell]`   | theme.dark          | `"Solarized (dark)"`                     | Any built-in theme (see [Themes](#themes)) |
| `[shell]`   | theme               | *(unset)*                                | Fixed theme override; comment out `theme.light` and `theme.dark` when setting this (see [Themes](#themes)) |
| `[results]` | changes             | `true`                                   | `true`, `false` |
| `[results]` | footer              | `true`                                   | `true`, `false` |
| `[results]` | format              | `"psql"`                                 | `"ascii"`, `"columnar"`, `"csv"`, `"expanded"`, `"html"`, `"json"`, `"jsonl"`, `"markdown"`, `"plain"`, `"psql"`, `"sqlite"`, `"tsv"`, `"unicode"`, `"xml"`, `"yaml"` |
| `[results]` | header              | `true`                                   | `true`, `false` |
| `[results]` | limit               | `100`                                    | `0` (no limit), or any positive integer |
| `[results]` | max_cell_bytes      | `0`                                      | `0` (no limit), or maximum byte length per cell before truncation |
| `[results]` | rows                | `true`                                   | `true`, `false` |
| `[results]` | timer               | `true`                                   | `true`, `false` |

### Note on `global.color` vs. `--color`

The `rsql` CLI's `--color` flag (and `COLOR` environment variable) defaults to `auto`, which sets
color dynamically based on whether `stdout` supports color. Because CLI flags are applied after
loading `rsql.toml`, `--color` overrides `global.color`. To force color on or off from the command
line or environment, use `--color always`, `--color never`, or `COLOR=never`.

## Themes

`rsql` supports all **7 built-in `syntect` syntax-highlighting themes**:

| Theme Name | Appearance |
|------------|------------|
| `Solarized (dark)` | Dark *(default for dark mode)* |
| `base16-ocean.dark` | Dark |
| `base16-eighties.dark` | Dark |
| `base16-mocha.dark` | Dark |
| `Solarized (light)` | Light *(default for light mode)* |
| `base16-ocean.light` | Light |
| `InspiredGitHub` | Light |

When `[shell] theme` is unset, `rsql` detects your terminal's background (via `COLORFGBG` or an
OSC 11 query) and falls back to OS dark/light mode (`dark-light`), selecting `theme.light` in light
mode and `theme.dark` in dark mode (or when appearance cannot be detected).

> **TOML syntax caution:** In TOML, `theme.light = "..."` and `theme.dark = "..."` define a nested
> `[shell.theme]` table. If you uncomment `theme = "..."` to pin a single theme, you **must comment
> out or remove** both `theme.light` and `theme.dark`; otherwise TOML rejects redefining `theme` as
> both a table and a string, causing `rsql` to log a warning and fall back to default settings.

## Example rsql.toml

```toml
[global]

# The locale to use. If not specified, an attempt will be made to detect
# the system locale, but if that fails, the default "en" (US English)
# locale will be used.
#locale = "en"

# Indicate if the program should exit after the first error occurs.
#
# Possible values:
#   true  - exit after the first error
#   false - continue processing after the first error
bail_on_error = false

# Restrict execution to read-only SQL statements.
#
# Possible values:
#   true  - allow only read-only SQL statements
#   false - allow all SQL statements
read_only = false

# Disable REPL dot-commands so only SQL statements can be executed.
#
# Possible values:
#   true  - disable dot-commands
#   false - allow dot-commands
sql_only = false

# Optional per-statement execution timeout (e.g., "30s", "500ms", "2m").
# 0 or unset disables the timeout.
#timeout = "30s"

# Indicate if color should be used in the output.
# Note: the CLI `--color` option (default: auto) overrides this value.
#
# Possible values:
#   true  - use color in the output
#   false - don't use color in the output
#color = true

# The string used to initiate a command.
#
# This is used to determine if a line is a command or not. For example,
# if the command identifier is set to ".", then any line that starts with
# a "." will be considered a command.
command_identifier = "."

# Indicate if executed commands should be echoed to the defined output.
#
# Possible values:
#   true     - echo executed commands
#   "prompt" - echo prompt and executed commands
#   false    - don't echo executed commands
echo = false

[log]

# The log level to use.
#
# Possible values:
#   "off"   - Designates that trace instrumentation should be completely
#             disabled.
#   "error" - Designates very serious errors.
#   "warn"  - Designates hazardous situations.
#   "info"  - Designates useful information.
#   "debug" - Designates lower priority information.
#   "trace" - Designates very low priority, often extremely verbose,
#             information.
level = "info"

# The frequency to rotate the logs.
#
# Possible values:
#   "minutely" - Rotate the logs minutely.
#   "hourly"   - Rotate the logs hourly.
#   "daily"    - Rotate the logs daily.
#   "never"    - Never rotate the logs.
rotation = "daily"

[shell]

# The key binding mode to use.
#
# Possible values:
#   "emacs" - use the Emacs key bindings
#   "vi"    - use the Vi key bindings
edit_mode = "emacs"

# Indicate if commands should be saved to the history file.
#
# Possible values:
#   true  - save commands to the history file
#   false - don't save commands to the history file
history.enabled = true

# Indicate if consecutive duplicate commands should be ignored when saving
# to the history file.
#
# Possible values:
#   true  - ignore duplicate commands (do not save duplicates)
#   false - save duplicate commands to the history file
history.ignore_dups = true

# The maximum number of history entries to keep.
#
# 0 means no limit.
history.limit = 1000

# Indicate if smart completions should be used.
#
# Possible values:
#   true  - smart completions are enabled
#   false - smart completions are disabled
smart.completions = true

# The theme to use when light mode is detected.
theme.light = "Solarized (light)"

# The theme to use when dark mode is detected.
theme.dark = "Solarized (dark)"

# The theme to use. This value overrides the light and dark mode themes
# when set. You must comment out theme.light and theme.dark above when
# enabling this option.
#
# Possible values:
#   "base16-ocean.dark"
#   "base16-eighties.dark"
#   "base16-mocha.dark"
#   "base16-ocean.light"
#   "InspiredGitHub"
#   "Solarized (dark)"
#   "Solarized (light)"
#theme = "Solarized (dark)"

[results]

# Indicate if changes should be displayed.
#
# Possible values:
#   true  - display the changes
#   false - don't display the changes
changes = true

# Indicate if footer should be displayed when displaying results.
#
# Possible values:
#   true  - display the footer
#   false - don't display the footer
footer = true

# The format to use for results.
#
# Possible values:
#   "ascii"    - ASCII characters to draw a table
#   "columnar" - Compact columnar JSON with row count and truncation metadata
#   "csv"      - Comma Separated Values (CSV)
#   "expanded" - PostgreSQL expanded vertical record layout
#   "html"     - HyperText Markup Language (HTML)
#   "json"     - JavaScript Object Notation (JSON)
#   "jsonl"    - JSON Lines (JSONL)
#   "markdown" - Markdown
#   "plain"    - Column based layout
#   "psql"     - PostgreSQL formatted table
#   "sqlite"   - SQLite formatted table
#   "tsv"      - Tab Separated Values (TSV)
#   "unicode"  - Unicode characters to draw a table
#   "xml"      - Extensible Markup Language (XML)
#   "yaml"     - YAML Ain't Markup Language (YAML)
format = "psql"

# Indicate if header should be displayed when displaying results.
#
# Possible values:
#   true  - display the header
#   false - don't display the header
header = true

# The maximum number of rows to display. 0 means no limit.
limit = 100

# The maximum byte length for individual cell values. 0 means no limit.
max_cell_bytes = 0

# Indicate if rows returned should be displayed.
#
# Possible values:
#   true  - display the rows
#   false - don't display the rows
rows = true

# Enable timer for commands.
#
# Possible values:
#   true  - enable timer
#   false - disable timer
timer = true
```

## Named Profiles (`profiles.toml` and `[profiles.<name>]`)

Named connection profiles can be managed with `rsql profile` (stored in `~/.rsql/profiles.toml`
with secrets kept in the OS keystore) or declared manually in `rsql.toml` under
`[profiles.<name>]`. If a profile name appears in both files, `profiles.toml` takes precedence:

```toml
[profiles.analytics]
url = "postgresql://ro_user:${secret}@db.example.com:5432/analytics"
description = "Read-only analytics replica"
format = "columnar"
limit = 100
max_cell_bytes = 4096
bail_on_error = true
read_only = true
timeout = "30s"
has_secret = true
```

See [CLI Options & Environment Variables](../chapter1/cli-options.md#named-profiles--os-keystore)
and [Using rsql with LLM Agents](../chapter1/llm-agents.md#credential-hygiene-with-named-profiles)
for setup and secret management details.

## Troubleshooting Configuration

- **Changes not taking effect:** Ensure you are editing the right file (`$HOME/.rsql/rsql.toml` on
  Linux/macOS or `%USERPROFILE%\.rsql\rsql.toml` on Windows; see
  [FAQ](./index.md#faq--tips--tricks)) and check whether an `RSQL_*` environment variable, `.env`
  entry, or CLI flag is overriding it.
- **Invalid TOML syntax:** If `rsql.toml` contains invalid TOML (for example, uncommenting `theme`
  without commenting out `theme.light` and `theme.dark`) or an unrecognized option value, `rsql`
  logs a warning and falls back to built-in default configuration values rather than aborting
  startup. Validate your file with a TOML linter and inspect `~/.rsql/logs/` if defaults are
  unexpectedly used.
- **Option-specific behavior:** See the relevant command documentation (such as
  [`.format`](../chapter2/format/index.md), [`.locale`](../chapter2/locale/index.md), and
  [CLI Options & Environment Variables](../chapter1/cli-options.md)).

For more details on runtime commands, see the [Commands](../chapter2/index.md) section.
