# bail

The `.bail` command controls how rsql handles errors during command execution. In interactive REPL
sessions, bail is off by default so rsql continues processing after an error. In non-interactive
runs (`-f`/`--file` or `-- <COMMANDS>...`) and in [agent mode](../../chapter1/llm-agents.md),
bail defaults to `on` so rsql immediately exits with status code `1` on the first error, which is
helpful for automation, CI/CD, and LLM agents.

## Usage

```text
.bail [on|off]
```

## When to use

- **Enable bail** (`on`) when running scripts where any error should halt execution.
- **Disable bail** (`off`) for interactive sessions or when you want to review multiple errors in one run.

## Examples

Show the current bail setting:

```text
.bail
```

Enable bail on first error (recommended for automation):

```text
.bail on
```

Disable bail on first error (recommended for exploration):

```text
.bail off
```

## Troubleshooting

- If your script stops unexpectedly, check if `.bail on` is set.
- If errors are being ignored, ensure `.bail off` is not set unintentionally.

## Related

- See the `bail_on_error` option in [rsql.toml configuration](../../appendix/rsql-toml.md) and
  `--bail` in [CLI Options & Environment Variables](../../chapter1/cli-options.md).
- For error handling in scripts and agents, see [Best Practices](../../chapter1/index.md#best-practices),
  [Interactive REPL & Scripting](../../chapter1/repl-and-scripting.md), and
  [Using rsql with LLM Agents](../../chapter1/llm-agents.md).

## Demonstration

<video width="640" height="480" controls>
  <source src="./demo.webm" type="video/webm">
  Your browser does not support the video tag.
</video>
