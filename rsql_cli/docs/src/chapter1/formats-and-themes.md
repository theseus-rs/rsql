# Output Formats & Themes

`rsql` provides **15 output formats** for interactive exploration, documentation, data export, and
LLM agent workflows, along with **7 built-in syntax-highlighting themes** and automatic dark/light
terminal detection.

## Output Formats

Set the output format using `--format <format>`, `RSQL_RESULTS_FORMAT`, `results.format` in
[`rsql.toml`](../appendix/rsql-toml.md), or the [`.format`](../chapter2/format/index.md) command
during a session.

### Human-Readable Table Formats

| Format | Description | Best For |
|--------|-------------|----------|
| `psql` *(default)* | PostgreSQL-style ASCII table with header rule (`-+-`) and column dividers (`\|`). | Everyday interactive terminal queries. |
| `unicode` | Box-drawing Unicode table borders (`┌─┬─┐`). | Clean terminal presentation with full Unicode support. |
| `ascii` | Plain ASCII grid borders (`+---+---+`). | Terminals or logs without Unicode box-drawing support. |
| `plain` | Aligned columns with no borders or dividers. | Minimal visual noise or quick copy-paste. |
| `sqlite` | Classic SQLite pipe-delimited output (`col1\|col2`). | Compatibility with SQLite CLI workflows. |
| `expanded` | Vertical key-value layout per row (`-[ RECORD 1 ]-`). | Wide tables with many columns or long text values. |

### Document & Markup Formats

| Format | Description | Best For |
|--------|-------------|----------|
| `markdown` | GitHub Flavored Markdown pipe table. | Pasting query results into docs, issues, or PRs. |
| `html` | Syntax-highlighted HTML `<table>` markup. | Embedding tables in web pages or reports. |

### Machine-Readable & Export Formats

| Format | Description | Best For |
|--------|-------------|----------|
| `columnar` | Compact JSON object with `columns`, array-of-arrays `rows`, `row_count`, `truncated`, and optional `elapsed_ms` (never emits a plain-text footer). | LLM agents and token-efficient API/scripting workflows. |
| `csv` | Comma-separated values (non-numeric fields quoted). | Spreadsheets and data pipelines. |
| `tsv` | Tab-separated values. | Unix text processing (`awk`, `cut`) and spreadsheets. |
| `json` | Pretty-printed JSON array of row objects (syntax-highlighted when color is enabled). | Scripting with `jq` and API workflows. |
| `jsonl` | JSON Lines (one compact JSON object per line). | Streaming large exports and log pipelines. |
| `xml` | Structured XML result document (syntax-highlighted when color is enabled). | XML-based integrations. |
| `yaml` | YAML list of row mappings (syntax-highlighted when color is enabled). | Configuration workflows and `yq`. |

### Format Examples

**`expanded`** (vertical record layout for wide rows):

```text
-[ RECORD 1 ]-
id   | 1
name | Ada Lovelace
-[ RECORD 2 ]-
id   | 2
name | Grace Hopper
```

**`json`**:

```json
[
  {
    "id": 1,
    "name": "Ada Lovelace"
  }
]
```

**`jsonl`**:

```json
{"id":1,"name":"Ada Lovelace"}
{"id":2,"name":"Grace Hopper"}
```

**`columnar`** (compact JSON with columns declared once and explicit truncation metadata):

```json
{"columns":["id","name"],"rows":[[1,"Ada Lovelace"],[2,"Grace Hopper"]],"row_count":2,"truncated":false,"elapsed_ms":1}
```

## Piping Machine-Readable Formats

By default, `rsql` prints a summary footer (such as `2 rows (1ms)`) after every result set, even
when using machine-readable formats like `json`, `jsonl`, `csv`, `tsv`, `xml`, or `yaml`. That
footer line will break strict parsers such as `jq`, `yq`, or CSV/XML readers.

Always disable the footer when piping or saving structured output:

```shell
# CLI flag
rsql -u "csv://people.csv" --format json --footer false -- "SELECT * FROM people;" | jq .

# Or using dot-commands in a script or REPL
rsql -u "csv://people.csv" -- ".format csv" ".footer off" ".output export.csv" "SELECT * FROM people;"
```

Tips for clean pipelines:

- Prefer `--format columnar` when you want valid JSON with `row_count` and `"truncated"` metadata
  in a single document—`columnar` never appends a plain-text footer even when `--footer` is `true`.
- In [agent mode](./llm-agents.md), `rsql` automatically switches to `json` with `--footer false`
  and disables ANSI color under `--color auto`.
- Add `--header false` (or `.header off`) if you want `csv`/`tsv` rows without a header row.
- With the default `--color auto`, ANSI color codes are automatically disabled when stdout is piped
  or redirected. If you force color elsewhere, pass `--color never` to guarantee plain text.

## Syntax Highlighting & Themes

`rsql` uses [`syntect`](https://github.com/trishume/syntect) to syntax-highlight SQL input in the
REPL and structured result formats (`columnar`, `json`, `jsonl`, `html`, `xml`, `yaml`). When stdout reports
truecolor support, 24-bit ANSI escape sequences are used; otherwise `rsql` falls back to 256-color
ANSI escapes.

### Built-in Themes

All 7 built-in `syntect` themes are supported:

| Theme Name | Appearance | Default Role |
|------------|------------|--------------|
| `Solarized (dark)` | Dark | Default dark theme (`theme.dark`) |
| `base16-ocean.dark` | Dark | Optional |
| `base16-eighties.dark` | Dark | Optional |
| `base16-mocha.dark` | Dark | Optional |
| `Solarized (light)` | Light | Default light theme (`theme.light`) |
| `base16-ocean.light` | Light | Optional |
| `InspiredGitHub` | Light | Optional |

### Automatic Dark / Light Detection

When `[shell] theme` is **not** set in [`rsql.toml`](../appendix/rsql-toml.md), `rsql` detects your
terminal's background appearance on startup:

1. Checks `COLORFGBG` or queries the terminal background color via OSC 11 (15ms timeout).
2. If terminal detection is unavailable, falls back to the operating system's light/dark appearance
   via `dark-light`.
3. Selects `shell.theme.light` for light mode, or `shell.theme.dark` for dark mode (and as the
   fallback if the mode cannot be determined).

### Configuring a Fixed Theme

To override automatic detection in `~/.rsql/rsql.toml`, comment out `theme.light` and `theme.dark`
and set `theme` directly:

```toml
[shell]
# Comment out theme.light and theme.dark before setting theme!
# theme.light = "Solarized (light)"
# theme.dark = "Solarized (dark)"
theme = "base16-ocean.dark"
```

> **Important TOML note:** Because `theme.light` and `theme.dark` define a nested `[shell.theme]`
> table in TOML, leaving either of them uncommented alongside `theme = "..."` makes the file invalid
> TOML. See [Configuration File (rsql.toml)](../appendix/rsql-toml.md#themes) for details.

## Related

- [Using rsql with LLM Agents](./llm-agents.md)
- [`.format` command](../chapter2/format/index.md)
- [`.footer` command](../chapter2/footer/index.md)
- [`.header` command](../chapter2/header/index.md)
- [`.color` command](../chapter2/color/index.md)
- [Configuration File (rsql.toml)](../appendix/rsql-toml.md)
