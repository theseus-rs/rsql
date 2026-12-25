# describe

The `.describe` command provides detailed information about a table or view in the current catalog's
current schema, including its columns, data types, nullability, and default values. For tables, it
also displays indexes, primary keys, and foreign key relationships. Primary keys and foreign keys
include an "Inferred" column indicating whether the relationship was declared in the database schema
or inferred from column naming conventions (such as a `user_id` column referencing a `users` table,
or a NOT NULL `id` column as a primary key). When describing a view, only columns are displayed.

## Usage

```text
.describe <table|view>
```

## When to use

- Use `.describe` to inspect table or view columns and types before writing queries or performing
  data transformations.
- Helpful for data exploration, debugging, and documentation.
- Use to discover primary key and foreign key relationships, including inferred relationships based
  on naming conventions.

## Examples

Describe the table named `users`:

```text
.describe users
```

Describe the view named `user_emails`:

```text
.describe user_emails
```

## Troubleshooting

- A table or view name is required; calling `.describe` without an argument returns a missing
  argument error.
- `.describe` looks up the object by name in the **current catalog's current schema** (qualified
  `schema.table` names are not parsed by `.describe`). Run `.tables` or `.views` to see the objects
  in the active schema, and use database SQL (such as `SET search_path` or `USE`) or connection URL
  options if you need to inspect another schema.
- Some drivers (such as Snowflake) do not expose schema metadata, so `.describe` cannot find tables
  there.

## Related

- [schemas](../schemas/index.md)
- [tables](../tables/index.md)
- [views](../views/index.md)
- [indexes](../indexes/index.md)
- [primary](../primary/index.md)
- [foreign](../foreign/index.md)

## Demonstration

<video width="640" height="480" controls>
  <source src="./demo.webm" type="video/webm">
  Your browser does not support the video tag.
</video>
