# format

The `.format` command displays or sets the output format for query results in rsql. This allows you
to tailor the display for readability, documentation, data export, or integration with other tools.
The default format is `psql` (or `json` in [agent mode](../../chapter1/llm-agents.md)), and 15
formats are available. Running `.format` with no arguments prints both the currently active format
and the full list of available formats.

## Usage

```text
.format [format]
```

## Available Formats

| Format     | Description                                                                         |
|------------|-------------------------------------------------------------------------------------|
| `ascii`    | ASCII characters to draw a table                                                    |
| `columnar` | Compact columnar JSON with `columns`, `rows`, `row_count`, and `truncated` metadata |
| `csv`      | [Comma Separated Values (CSV)](https://www.ietf.org/rfc/rfc4180.txt)                |
| `expanded` | [PostgreSQL Expanded Format](https://www.postgresql.org/docs/current/app-psql.html) |
| `html`     | [HyperText Markup Language (HTML)](https://html.spec.whatwg.org/multipage/)         |
| `json`     | [JavaScript Object Notation (JSON)](https://datatracker.ietf.org/doc/html/rfc8259)  |
| `jsonl`    | [JSON Lines (JSONL)](https://jsonlines.org/)                                        |
| `markdown` | [Markdown](https://www.markdownguide.org/extended-syntax/#tables)                   |
| `plain`    | Column based layout                                                                 |
| `psql`     | [PostgreSQL Standard Format](https://www.postgresql.org/docs/current/app-psql.html) |
| `sqlite`   | SQLite formatted table                                                              |
| `tsv`      | [Tab Separated Values (TSV)](https://en.wikipedia.org/wiki/Tab-separated_values)    |
| `unicode`  | Unicode characters to draw a table                                                  |
| `xml`      | [Extensible Markup Language (XML)](https://www.w3.org/TR/xml11/)                    |
| `yaml`     | [YAML Ain't Markup Language (YAML)](https://yaml.org/spec/1.2.2/)                   |

## When to use

- Use `unicode`, `ascii`, or `psql` for interactive exploration.
- Use `columnar` for LLM agents and token-efficient JSON output with explicit truncation signaling
  (no plain-text footer is appended).
- Use `csv`, `tsv`, `json`, `jsonl`, `xml`, or `yaml` for exporting data or integrating with other
  tools. When piping or saving these machine-readable formats, pair them with `.footer off` (or the
  CLI flag `--footer false`) so the trailing row-count/timing footer is not appended to the output.
- Use `markdown` or `html` for documentation or reporting.
- Use `expanded` for wide tables or when you want each row displayed vertically.

## Examples

Show the current format and list all available formats:

```text
.format
```

Set the format mode to `ascii`:

```text
.format ascii
```

Set the format mode to `json` without a footer for clean machine-readable output:

```text
.format json
.footer off
```

## Troubleshooting

- If output looks garbled in your terminal, try switching to `ascii` or `plain`.
- If a JSON, CSV, XML, or YAML parser fails on the last line, disable the footer with `.footer off`
  or `--footer false`.
- For large exports, prefer `csv`, `tsv`, or `jsonl` for best performance.

## Related

- See [Output Formats & Themes](../../chapter1/formats-and-themes.md) for format examples and piping
  tips.
- See [Using rsql with LLM Agents](../../chapter1/llm-agents.md) for using `columnar` and `json` in
  agent workflows.
- See the `format` option in [rsql.toml configuration](../../appendix/rsql-toml.md).
- For header/footer control, see [header](../header/index.md) and [footer](../footer/index.md).

## Demonstration

<video width="640" height="480" controls>
  <source src="./demo.webm" type="video/webm">
  Your browser does not support the video tag.
</video>
