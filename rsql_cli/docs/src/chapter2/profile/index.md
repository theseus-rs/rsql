# profile

The `.profile` command summarizes column-level data statistics for a table or view in the current
schema, including total row count, null counts and percentages, distinct value counts, minimum and
maximum values, and the most frequent values for low-cardinality columns. When the active output
format is a JSON format (`json`, `jsonl`, or `columnar`), `.profile` emits a single structured JSON
document; otherwise it renders a formatted table.

## Usage

```text
.profile <table|view> [top_k]
```

`top_k` controls the maximum number of frequent values displayed per low-cardinality column
(default `5`; pass `0` to omit top values).

## Examples

Profile the `orders` table as JSON:

```shell
rsql --url "sqlite://app.db" --format json -- ".profile orders"
```

Profile the `users` table showing up to 10 top values per low-cardinality column:

```text
.profile users 10
```

## Related

- [Using rsql with LLM Agents](../../chapter1/llm-agents.md)
- [schema](../schema/index.md)
- [sample](../sample/index.md)
- [describe](../describe/index.md)

## Demonstration

<video width="640" height="480" controls>
  <source src="./demo.webm" type="video/webm">
  Your browser does not support the video tag.
</video>
