# system

The `.system` command executes an operating system program directly from within `rsql` and writes
its combined stdout and stderr to the current output destination.

Because `.system` spawns the command directly (not through a system shell), shell features such as
pipes (`|`), redirects (`>`), glob expansion (`*`), environment variable expansion, and shell
builtins are not interpreted automatically—invoke a shell explicitly (such as `sh -c '...'` on
Unix or `cmd /C ...` on Windows) when you need them.

## Usage

```text
.system <command> [args]
```

## When to use

- Use `.system` to run external tools (such as `ls`, `pwd`, `cat`, or custom scripts) without
  leaving `rsql`.
- Helpful for inspecting local files, checking directories, or mixing OS commands with SQL scripts.

## Examples

Print the current working directory:

```text
.system pwd
```

List the current directory:

```text
.system ls -l
```

Run a command that uses shell pipes, globs, or builtins by invoking `sh -c`:

```text
.system sh -c "ls -1 *.csv | head -n 5"
```

Run a local script with arguments:

```text
.system ./myscript.sh arg1 arg2
```

## Troubleshooting

- **Disabled in agent mode and `--sql-only` mode:** `.system` is automatically blocked when
  [agent mode](../../chapter1/llm-agents.md) is active (`--agent yes` or auto-detected AI coding
  agent) or when `--sql-only` is enabled. Pass `--agent no` if you intentionally need `.system`
  from inside an agent environment.
- **Shell syntax fails (pipes, redirects, `*`, `cd`, etc.):** `.system` does not wrap commands in a
  shell. Pass the pipeline to `sh -c "..."` (Linux/macOS) or `cmd /C "..."` (Windows).
- **Exit status behavior:** `.system` writes both stdout and stderr to the current output
  destination and does **not** fail or trigger `.bail on` when the child process exits with a
  non-zero status code; it only errors if the executable cannot be spawned (for example, missing
  command name or executable not found in `PATH`).
- **Output destination:** Command output follows `.output` and `.tee` redirection.

## Related

- For output redirection, see [output](../output/index.md) and [tee](../tee/index.md).
- For scripting and agent guardrails, see [read](../read/index.md), [sleep](../sleep/index.md),
  [Interactive REPL & Scripting](../../chapter1/repl-and-scripting.md), and
  [Using rsql with LLM Agents](../../chapter1/llm-agents.md).

## Demonstration

<video width="640" height="480" controls>
  <source src="./demo.webm" type="video/webm">
  Your browser does not support the video tag.
</video>
