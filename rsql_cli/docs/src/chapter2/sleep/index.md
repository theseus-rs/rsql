# sleep

The `.sleep` command pauses `rsql` for a specified number of seconds. Fractional seconds (such as
`0.5` or `.5`) are supported. When no duration is provided, `.sleep` defaults to `1` second.

## Usage

```text
.sleep [seconds]
```

## When to use

- Use `.sleep` in scripts to introduce delays between polling queries or asynchronous database
  operations.
- Useful for demos, tutorials, and terminal recordings to pace automated command execution.

## Examples

Sleep for the default of 1 second:

```text
.sleep
```

Sleep for 3 seconds:

```text
.sleep 3
```

Sleep for 0.5 seconds:

```text
.sleep 0.5
```

## Troubleshooting

- If `.sleep` returns an invalid option error, ensure the argument is a valid number (for example,
  `2` or `0.5`).
- Negative durations clamp to `0` milliseconds and return immediately.

## Related

- See [read](../read/index.md) and [Interactive REPL & Scripting](../../chapter1/repl-and-scripting.md)
  for scripting workflows.

## Demonstration

<video width="640" height="480" controls>
  <source src="./demo.webm" type="video/webm">
  Your browser does not support the video tag.
</video>
