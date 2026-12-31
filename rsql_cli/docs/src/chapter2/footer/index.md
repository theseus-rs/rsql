# footer

The `.footer` command controls whether rsql displays a footer after query results. The footer
typically shows summary information such as row counts (including a `(truncated)` indicator when
more rows existed beyond [`.limit`](../limit/index.md)) and execution time. By default, the footer
is displayed in interactive sessions and disabled in [agent mode](../../chapter1/llm-agents.md).
The `columnar` format never emits a plain-text footer, encoding `row_count`, `truncated`, and
optional `elapsed_ms` directly in JSON instead.

## Usage

```text
.footer [on|off]
```

## When to use

- Enable the footer (`on`) to see summary information after each query—useful for data analysis and performance
  monitoring.
- Disable the footer (`off`) for a cleaner output, especially when exporting or piping machine-readable formats
  (`json`, `jsonl`, `csv`, `tsv`, `xml`, `yaml`).

## Examples

Show the current footer setting:

```text
.footer
```

Enable the footer:

```text
.footer on
```

Disable the footer:

```text
.footer off
```

## Troubleshooting

- If you do not see summary information, ensure `.footer on` is set.
- For minimal output, use `.footer off` in combination with `.header off` and `.changes off`.

## Related

- See the `footer` option in [rsql.toml configuration](../../appendix/rsql-toml.md) and `--footer` in
  [CLI Options & Environment Variables](../../chapter1/cli-options.md).
- For output customization, see [format](../format/index.md), [header](../header/index.md),
  and [changes](../changes/index.md).

## Demonstration

<video width="640" height="480" controls>
  <source src="./demo.webm" type="video/webm">
  Your browser does not support the video tag.
</video>
