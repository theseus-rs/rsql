# schema

The `.schema` command exports the complete schema metadata for the current catalog's current schema
(or a single specified table or view) in one shot. When the active output format is a JSON format
(`json`, `jsonl`, or `columnar`), `.schema` outputs a single structured JSON document containing
tables, columns, primary keys, foreign keys (including inferred relationships), indexes, and views.
For all other output formats, `.schema` emits SQL DDL statements using the active connection's SQL
dialect.

## Usage

```text
.schema [table|view] [--json|--ddl]
```

## Examples

Export the entire active schema as JSON:

```shell
rsql --url "sqlite://app.db" --format json -- ".schema"
```

Export SQL DDL for a single table even while using JSON output:

```text
.schema users --ddl
```

## Related

- [Using rsql with LLM Agents](../../chapter1/llm-agents.md)
- [describe](../describe/index.md)
- [profile](../profile/index.md)
- [sample](../sample/index.md)
- [tables](../tables/index.md)
- [views](../views/index.md)

## Demonstration

<video width="640" height="480" controls>
  <source src="./demo.webm" type="video/webm">
  Your browser does not support the video tag.
</video>
