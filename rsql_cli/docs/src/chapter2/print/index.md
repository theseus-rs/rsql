# print

The `.print` command outputs one or more strings to the current output destination (console, file,
or clipboard if redirected). Running `.print` with no arguments prints a blank line. When multiple
arguments are passed, each argument is printed on its own line.

## Usage

```text
.print [string...]
```

## When to use

- Use `.print` to display custom messages, progress updates, blank lines, or script annotations.
- Helpful for marking sections in output files or logs.

## Examples

Print a message to the output:

```text
.print "hello, world!"
```

Print a blank line:

```text
.print
```

Print multiple lines in a single command:

```text
.print "Section 1" "--------------------"
```

## Troubleshooting

- If you do not see the message, check if output is redirected (see `.output`).
- Quote arguments that contain spaces so they stay on one line instead of being split into separate
  lines.

## Related

- For output redirection, see [output](../output/index.md) and [tee](../tee/index.md).

## Demonstration

<video width="640" height="480" controls>
  <source src="./demo.webm" type="video/webm">
  Your browser does not support the video tag.
</video>
