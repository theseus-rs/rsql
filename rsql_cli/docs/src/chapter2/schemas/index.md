# schemas

The `.schemas` command lists all schemas available in the **current catalog** of the connected data
source, along with an indicator showing which schema is currently active. Schemas are logical
containers for tables, views, and other database objects, and are especially important in
multi-tenant or enterprise databases.

## Usage

```text
.schemas
```

## When to use

- Use `.schemas` to discover available schemas in the current catalog and verify which schema is
  active.
- Helpful for exploring unfamiliar databases, organizing queries, or verifying access permissions.

## Examples

List all schemas in the current catalog:

```text
.schemas
```

## Troubleshooting

- If no schemas are listed, ensure your connection has the necessary permissions.
- `.schemas` is read-only and lists schemas; to switch the active schema, use database-specific SQL
  (such as `SET search_path` in PostgreSQL or `USE` in MySQL/SQL Server) or connection URL options.
- Some databases may expose only a single default schema or no schema metadata.

## Related

- See also: [catalogs](../catalogs/index.md), [tables](../tables/index.md), and
  [views](../views/index.md) for further exploration.

## Demonstration

<video width="640" height="480" controls>
  <source src="./demo.webm" type="video/webm">
  Your browser does not support the video tag.
</video>
