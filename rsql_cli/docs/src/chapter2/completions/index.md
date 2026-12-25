# completions

The `.completions` command enables or disables smart SQL completions in the interactive REPL. Smart
completions inspect your connection metadata to suggest context-aware **SQL keywords, schemas,
tables, table aliases, and columns** as you press `Tab`. Dot-commands are not tab-completed.

By default, smart completions are enabled (`on`). Turning smart completions off (`.completions off`)
falls back to static SQL keyword completion without querying schema metadata.

## Usage

```text
.completions [on|off]
```

## When to use

- Enable smart completions (`on`) for interactive sessions to autocomplete schemas, tables, aliases,
  and column names while writing SQL.
- Disable smart completions (`off`) to fall back to static SQL keyword completion—useful on very
  large schemas or connections where metadata lookups are slow.

## Examples

Show the current completions setting:

```text
.completions
```

Enable smart SQL completions:

```text
.completions on
```

Fall back to static SQL keyword completion:

```text
.completions off
```

## Troubleshooting

- If schema/table/column completions do not appear, ensure `.completions on` is set and that the
  connected driver exposes metadata (try `.tables` to verify).
- Remember that tab completion applies to SQL queries, not dot-commands; dot-commands support unique
  prefix matching instead (for example, `.desc` for `.describe`).

## Related

- See `smart.completions` in [rsql.toml configuration](../../appendix/rsql-toml.md).
- See [Interactive REPL & Scripting](../../chapter1/repl-and-scripting.md) and
  [history](../history/index.md).

## Demonstration

<video width="640" height="480" controls>
  <source src="./demo.webm" type="video/webm">
  Your browser does not support the video tag.
</video>
