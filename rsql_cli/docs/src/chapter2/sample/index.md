# sample

The `.sample` command fetches and displays sample rows from a table or view in the current schema
using the active output format.

## Usage

```text
.sample <table|view> [limit]
```

`limit` defaults to `5` rows when omitted.

## Examples

Inspect 5 sample rows from the `users` table:

```text
.sample users
```

Inspect 10 sample rows formatted as JSON:

```shell
rsql --url "csv://sales.csv" --format json --footer false -- ".sample sales 10"
```

## Related

- [Using rsql with LLM Agents](../../chapter1/llm-agents.md)
- [profile](../profile/index.md)
- [schema](../schema/index.md)
- [describe](../describe/index.md)

## Demonstration

<video width="640" height="480" controls>
  <source src="./demo.webm" type="video/webm">
  Your browser does not support the video tag.
</video>
