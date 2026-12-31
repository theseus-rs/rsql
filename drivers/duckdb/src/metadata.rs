use indoc::indoc;
use rsql_driver::{
    Catalog, Column, Connection, ConnectionExt, ForeignKey, Index, Metadata, PrimaryKey,
    QueryResultExt, Result, Schema, Table, ValueRef, View,
};

pub(crate) async fn get_metadata(connection: &mut dyn Connection) -> Result<Metadata> {
    let mut metadata = Metadata::with_dialect(connection.dialect());

    retrieve_catalogs(connection, &mut metadata).await?;

    Ok(metadata)
}

async fn retrieve_catalogs(connection: &mut dyn Connection, metadata: &mut Metadata) -> Result<()> {
    let mut catalogs = Vec::new();
    let sql = indoc! { r"
        SELECT
            catalog_name,
            catalog_name = current_database() AS current_catalog
        FROM
            information_schema.schemata
        GROUP BY
            catalog_name
        ORDER BY
            catalog_name
    "};
    let mut query_result = connection.query(sql, ()).await?;

    while let Some(row) = query_result.next().await? {
        let catalog_name = row.get_ref(0)?.to_string();
        let current = matches!(row.get_ref(1)?, ValueRef::Bool(true));
        catalogs.push(Catalog::new(catalog_name, current));
    }
    drop(query_result);

    for mut catalog in catalogs {
        if catalog.current() {
            retrieve_schemas(connection, &mut catalog).await?;
        }
        metadata.add(catalog);
    }

    Ok(())
}

async fn retrieve_schemas(connection: &mut dyn Connection, catalog: &mut Catalog) -> Result<()> {
    let mut schemas = Vec::new();
    let sql = indoc! { r"
        SELECT
            schema_name,
            schema_name = current_schema() AS current_schema
        FROM
            information_schema.schemata
        WHERE
            catalog_name = current_database()
        GROUP BY
            schema_name
        ORDER BY
            schema_name
    "};
    let mut query_result = connection.query(sql, ()).await?;

    while let Some(row) = query_result.next().await? {
        let schema_name = row.get_ref(0)?.to_string();
        let current = matches!(row.get_ref(1)?, ValueRef::Bool(true));
        schemas.push(Schema::new(schema_name, current));
    }
    drop(query_result);

    for mut schema in schemas {
        if schema.current() {
            retrieve_tables(connection, &mut schema).await?;
            retrieve_views(connection, &mut schema).await?;
            retrieve_indexes(connection, &mut schema).await?;
            retrieve_primary_keys(connection, &mut schema).await?;
            retrieve_foreign_keys(connection, &mut schema).await?;
        }
        catalog.add(schema);
    }

    Ok(())
}

async fn retrieve_views(connection: &mut dyn Connection, schema: &mut Schema) -> Result<()> {
    let sql = indoc! { r"
            SELECT
                c.table_name,
                c.column_name,
                c.data_type,
                c.is_nullable,
                c.column_default
            FROM
                information_schema.columns c
                JOIN information_schema.tables t
                    ON c.table_catalog = t.table_catalog
                    AND c.table_schema = t.table_schema
                    AND c.table_name = t.table_name
            WHERE
                c.table_catalog = current_database()
                AND c.table_schema = current_schema()
                AND t.table_type = 'VIEW'
            ORDER BY
                c.table_name,
                c.ordinal_position
        "};
    let mut query_result = connection.query(sql, ()).await?;

    while let Some(row) = query_result.next().await? {
        let view_name_ref = row.get_ref(0)?;
        let column_name = row.get_ref(1)?.to_string();
        let column_type = row.get_ref(2)?.to_string();
        let not_null = row.get_ref(3)?.as_str() == Some("NO");
        let default_ref = row.get_ref(4)?;
        let default_value = (!default_ref.is_null()).then(|| default_ref.to_string());

        let column = Column::new(column_name, column_type, not_null, default_value);
        if let Some(view_name) = view_name_ref.as_str() {
            if let Some(view) = schema.get_view_mut(view_name) {
                view.add_column(column);
            } else {
                let mut view = View::new(view_name);
                view.add_column(column);
                schema.add_view(view);
            }
        } else {
            let view_name = view_name_ref.to_string();
            if let Some(view) = schema.get_view_mut(&view_name) {
                view.add_column(column);
            } else {
                let mut view = View::new(view_name);
                view.add_column(column);
                schema.add_view(view);
            }
        }
    }

    Ok(())
}

async fn retrieve_tables(connection: &mut dyn Connection, schema: &mut Schema) -> Result<()> {
    let sql = indoc! { r"
            SELECT
                c.table_name,
                c.column_name,
                c.data_type,
                c.is_nullable,
                c.column_default
            FROM
                information_schema.columns c
                JOIN information_schema.tables t
                    ON c.table_catalog = t.table_catalog
                    AND c.table_schema = t.table_schema
                    AND c.table_name = t.table_name
            WHERE
                c.table_catalog = current_database()
                AND c.table_schema = current_schema()
                AND t.table_type = 'BASE TABLE'
            ORDER BY
                c.table_name,
                c.ordinal_position
        "};
    let mut query_result = connection.query(sql, ()).await?;

    while let Some(row) = query_result.next().await? {
        let table_name_ref = row.get_ref(0)?;
        let column_name = row.get_ref(1)?.to_string();
        let column_type = row.get_ref(2)?.to_string();
        let not_null = row.get_ref(3)?.as_str() == Some("NO");
        let default_ref = row.get_ref(4)?;
        let default_value = (!default_ref.is_null()).then(|| default_ref.to_string());

        let column = Column::new(column_name, column_type, not_null, default_value);
        if let Some(table_name) = table_name_ref.as_str() {
            if let Some(table) = schema.get_mut(table_name) {
                table.add_column(column);
            } else {
                let mut table = Table::new(table_name);
                table.add_column(column);
                schema.add(table);
            }
        } else {
            let table_name = table_name_ref.to_string();
            if let Some(table) = schema.get_mut(&table_name) {
                table.add_column(column);
            } else {
                let mut table = Table::new(table_name);
                table.add_column(column);
                schema.add(table);
            }
        }
    }

    Ok(())
}

fn find_first_unquoted_paren(sql: &str) -> Option<usize> {
    let bytes = sql.as_bytes();
    let mut i = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    while let Some(&b) = bytes.get(i) {
        if in_single {
            if b == b'\'' {
                if bytes.get(i + 1) == Some(&b'\'') {
                    i += 1;
                } else {
                    in_single = false;
                }
            }
        } else if in_double {
            if b == b'"' {
                if bytes.get(i + 1) == Some(&b'"') {
                    i += 1;
                } else {
                    in_double = false;
                }
            }
        } else {
            match b {
                b'\'' => in_single = true,
                b'"' => in_double = true,
                b'(' => return Some(i),
                _ => {}
            }
        }
        i += 1;
    }
    None
}

fn parse_index_columns(sql: &str) -> Vec<String> {
    let Some(open) = find_first_unquoted_paren(sql) else {
        return Vec::new();
    };
    let mut depth = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut end = None;
    let bytes = sql.as_bytes();
    let mut i = open;
    while let Some(&b) = bytes.get(i) {
        if in_single {
            if b == b'\'' {
                if bytes.get(i + 1) == Some(&b'\'') {
                    i += 1;
                } else {
                    in_single = false;
                }
            }
        } else if in_double {
            if b == b'"' {
                if bytes.get(i + 1) == Some(&b'"') {
                    i += 1;
                } else {
                    in_double = false;
                }
            }
        } else {
            match b {
                b'\'' => in_single = true,
                b'"' => in_double = true,
                b'(' => depth += 1,
                b')' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        end = Some(i);
                        break;
                    }
                }
                _ => {}
            }
        }
        i += 1;
    }
    let Some(close) = end else {
        return Vec::new();
    };
    let Some(inner) = sql.get(open + 1..close) else {
        return Vec::new();
    };
    let mut columns = Vec::new();
    let mut part_start = 0usize;
    depth = 0;
    in_single = false;
    in_double = false;
    let inner_bytes = inner.as_bytes();
    let mut j = 0;
    while let Some(&b) = inner_bytes.get(j) {
        if in_single {
            if b == b'\'' {
                if inner_bytes.get(j + 1) == Some(&b'\'') {
                    j += 1;
                } else {
                    in_single = false;
                }
            }
        } else if in_double {
            if b == b'"' {
                if inner_bytes.get(j + 1) == Some(&b'"') {
                    j += 1;
                } else {
                    in_double = false;
                }
            }
        } else {
            match b {
                b'\'' => in_single = true,
                b'"' => in_double = true,
                b'(' => depth += 1,
                b')' => depth = depth.saturating_sub(1),
                b',' if depth == 0 => {
                    if let Some(segment) = inner.get(part_start..j) {
                        let col = clean_index_column_token(segment);
                        if !col.is_empty() {
                            columns.push(col);
                        }
                    }
                    part_start = j + 1;
                }
                _ => {}
            }
        }
        j += 1;
    }
    if let Some(tail) = inner.get(part_start..) {
        let last = clean_index_column_token(tail);
        if !last.is_empty() {
            columns.push(last);
        }
    }
    columns
}

fn strip_trailing_ascii_keyword<'a>(s: &'a str, keyword: &str) -> Option<&'a str> {
    let trimmed = s.trim_end();
    if trimmed.len() <= keyword.len() {
        return None;
    }
    let split = trimmed.len() - keyword.len();
    let suffix = trimmed.get(split..)?;
    if !suffix.eq_ignore_ascii_case(keyword) {
        return None;
    }
    let prefix = trimmed.get(..split)?;
    let last_char = prefix.chars().next_back()?;
    last_char.is_whitespace().then(|| prefix.trim_end())
}

fn clean_index_column_token(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(stripped) = trimmed.strip_prefix('"') {
        let mut out = String::new();
        let mut chars = stripped.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    let _ = chars.next();
                    out.push('"');
                } else {
                    return out;
                }
            } else {
                out.push(ch);
            }
        }
    }
    let mut current = trimmed;
    loop {
        if let Some(rest) = strip_trailing_ascii_keyword(current, "FIRST")
            .and_then(|r| strip_trailing_ascii_keyword(r, "NULLS"))
        {
            current = rest;
            continue;
        }
        if let Some(rest) = strip_trailing_ascii_keyword(current, "LAST")
            .and_then(|r| strip_trailing_ascii_keyword(r, "NULLS"))
        {
            current = rest;
            continue;
        }
        if let Some(rest) = strip_trailing_ascii_keyword(current, "ASC")
            .or_else(|| strip_trailing_ascii_keyword(current, "DESC"))
        {
            current = rest;
            continue;
        }
        break;
    }
    current.to_string()
}

async fn retrieve_indexes(connection: &mut dyn Connection, schema: &mut Schema) -> Result<()> {
    let sql = indoc! {r"
            SELECT
                table_name,
                index_name,
                sql,
                is_unique
            FROM
                duckdb_indexes()
            WHERE
                database_name = current_database()
                AND schema_name = current_schema()
            ORDER BY
                table_name,
                index_name
        "};
    let mut query_result = connection.query(sql, ()).await?;

    while let Some(row) = query_result.next().await? {
        let table_name_ref = row.get_ref(0)?;
        let index_name = row.get_ref(1)?.to_string();
        let sql_ref = row.get_ref(2)?;
        let ValueRef::Bool(unique) = row.get_ref(3)? else {
            continue;
        };

        let sql_owned;
        let sql_str = if let Some(s) = sql_ref.as_str() {
            s
        } else {
            sql_owned = sql_ref.to_string();
            sql_owned.as_str()
        };
        let columns = parse_index_columns(sql_str);

        let table = if let Some(name) = table_name_ref.as_str() {
            schema.get_mut(name)
        } else {
            let owned = table_name_ref.to_string();
            schema.get_mut(&owned)
        };
        if let Some(table) = table {
            let index = Index::new(index_name, columns, unique);
            table.add_index(index);
        }
    }

    Ok(())
}

async fn retrieve_primary_keys(connection: &mut dyn Connection, schema: &mut Schema) -> Result<()> {
    let sql = indoc! {r"
            SELECT
                kcu.table_name,
                tc.constraint_name,
                kcu.column_name
            FROM
                information_schema.table_constraints tc
                JOIN information_schema.key_column_usage kcu
                    ON tc.constraint_name = kcu.constraint_name
                    AND tc.constraint_catalog = kcu.constraint_catalog
                    AND tc.table_catalog = kcu.table_catalog
                    AND tc.table_schema = kcu.table_schema
                    AND tc.table_name = kcu.table_name
            WHERE
                tc.constraint_type = 'PRIMARY KEY'
                AND tc.table_catalog = current_database()
                AND tc.table_schema = current_schema()
            ORDER BY
                kcu.table_name,
                tc.constraint_name,
                kcu.ordinal_position
        "};
    let mut query_result = connection.query(sql, ()).await?;

    let mut pending: Vec<(String, String, Vec<String>)> = Vec::new();
    while let Some(row) = query_result.next().await? {
        let table_name = row.get_ref(0)?.to_string();
        let constraint_name = row.get_ref(1)?.to_string();
        let column_name = row.get_ref(2)?.to_string();

        if let Some((_, _, cols)) = pending
            .iter_mut()
            .find(|(t, c, _)| *t == table_name && *c == constraint_name)
        {
            if !cols.contains(&column_name) {
                cols.push(column_name);
            }
        } else {
            pending.push((table_name, constraint_name, vec![column_name]));
        }
    }

    for (table_name, constraint_name, columns) in pending {
        if let Some(table) = schema.get_mut(&table_name)
            && table.primary_key().is_none()
        {
            let pk = PrimaryKey::new(constraint_name, columns, false);
            table.set_primary_key(pk);
        }
    }

    Ok(())
}

type PendingFk = (String, String, Vec<String>, String, Vec<String>);

async fn retrieve_foreign_keys(connection: &mut dyn Connection, schema: &mut Schema) -> Result<()> {
    let sql = indoc! {r"
            SELECT
                kcu.table_name,
                kcu.constraint_name,
                kcu.column_name,
                rcu.table_name AS referenced_table_name,
                rcu.column_name AS referenced_column_name
            FROM
                information_schema.table_constraints tc
                JOIN information_schema.key_column_usage kcu
                    ON tc.constraint_name = kcu.constraint_name
                    AND tc.constraint_catalog = kcu.constraint_catalog
                    AND tc.table_catalog = kcu.table_catalog
                    AND tc.table_schema = kcu.table_schema
                    AND tc.table_name = kcu.table_name
                JOIN information_schema.referential_constraints rc
                    ON rc.constraint_name = tc.constraint_name
                    AND rc.constraint_catalog = tc.constraint_catalog
                    AND rc.constraint_schema = tc.table_schema
                JOIN information_schema.key_column_usage rcu
                    ON rcu.constraint_name = rc.unique_constraint_name
                    AND rcu.constraint_catalog = rc.unique_constraint_catalog
                    AND rcu.constraint_schema = rc.unique_constraint_schema
                    AND rcu.ordinal_position = COALESCE(kcu.position_in_unique_constraint, kcu.ordinal_position)
            WHERE
                tc.constraint_type = 'FOREIGN KEY'
                AND tc.table_catalog = current_database()
                AND tc.table_schema = current_schema()
            ORDER BY
                kcu.table_name,
                kcu.constraint_name,
                kcu.ordinal_position
        "};
    let mut query_result = connection.query(sql, ()).await?;

    let mut pending: Vec<PendingFk> = Vec::new();
    while let Some(row) = query_result.next().await? {
        let table_name = row.get_ref(0)?.to_string();
        let constraint_name = row.get_ref(1)?.to_string();
        let column_name = row.get_ref(2)?.to_string();
        let referenced_table = row.get_ref(3)?.to_string();
        let referenced_column = row.get_ref(4)?.to_string();

        if let Some((_, _, cols, _, ref_cols)) = pending
            .iter_mut()
            .find(|(t, c, _, _, _)| *t == table_name && *c == constraint_name)
        {
            cols.push(column_name);
            ref_cols.push(referenced_column);
        } else {
            pending.push((
                table_name,
                constraint_name,
                vec![column_name],
                referenced_table,
                vec![referenced_column],
            ));
        }
    }

    for (table_name, constraint_name, columns, referenced_table, referenced_columns) in pending {
        if let Some(table) = schema.get_mut(&table_name)
            && table.get_foreign_key(&constraint_name).is_none()
        {
            let fk = ForeignKey::new(
                constraint_name,
                columns,
                referenced_table,
                referenced_columns,
                false,
            );
            table.add_foreign_key(fk);
        }
    }

    Ok(())
}

#[cfg(test)]
mod test {
    use super::*;
    use rsql_driver::Driver;

    const DATABASE_URL: &str = "duckdb://";

    #[tokio::test]
    async fn test_schema() -> Result<()> {
        let driver = crate::Driver;
        let mut connection = driver.connect(DATABASE_URL).await?;

        let _ = connection
            .execute(
                "CREATE TABLE contacts (id INTEGER PRIMARY KEY, email VARCHAR(20) UNIQUE)",
                (),
            )
            .await?;
        let _ = connection
            .execute(
                "CREATE UNIQUE INDEX contacts_email_idx ON contacts (email)",
                (),
            )
            .await?;
        let _ = connection
            .execute(
                "CREATE TABLE users (id INTEGER PRIMARY KEY, email VARCHAR(20) UNIQUE)",
                (),
            )
            .await?;
        let _ = connection
            .execute("CREATE UNIQUE INDEX users_email_idx ON users (email)", ())
            .await?;

        let metadata = connection.metadata().await?;
        assert_eq!(metadata.catalogs().len(), 3);
        let catalog = metadata.current_catalog().expect("catalog");
        assert_eq!(catalog.schemas().len(), 1);
        let schema = catalog.current_schema().expect("schema");
        assert_eq!(schema.tables().len(), 2);

        let contacts_table = schema.get("contacts").expect("contacts table");
        assert_eq!(contacts_table.name(), "contacts");
        assert_eq!(contacts_table.columns().len(), 2);
        let id_column = contacts_table.get_column("id").expect("id column");
        assert_eq!(id_column.name(), "id");
        assert_eq!(id_column.data_type(), "INTEGER");
        assert!(id_column.not_null());
        assert_eq!(id_column.default(), None);
        let email_column = contacts_table.get_column("email").expect("email column");
        assert_eq!(email_column.name(), "email");
        assert_eq!(email_column.data_type(), "VARCHAR");
        assert!(!email_column.not_null());
        assert_eq!(email_column.default(), None);

        assert_eq!(contacts_table.indexes().len(), 1);
        let email_index = contacts_table
            .get_index("contacts_email_idx")
            .expect("index");
        assert_eq!(email_index.name(), "contacts_email_idx");
        assert_eq!(email_index.columns(), ["email"]);
        assert!(email_index.unique());
        let pk = contacts_table.primary_key().expect("primary key");
        assert_eq!(pk.columns(), &["id".to_string()]);
        assert!(!pk.inferred());

        let users_table = schema.get("users").expect("users table");
        assert_eq!(users_table.name(), "users");
        assert_eq!(users_table.columns().len(), 2);
        let id_column = users_table.get_column("id").expect("id column");
        assert_eq!(id_column.name(), "id");
        assert_eq!(id_column.data_type(), "INTEGER");
        assert!(id_column.not_null());
        assert_eq!(id_column.default(), None);
        let email_column = users_table.get_column("email").expect("email column");
        assert_eq!(email_column.name(), "email");
        assert_eq!(email_column.data_type(), "VARCHAR");
        assert!(!email_column.not_null());
        assert_eq!(email_column.default(), None);

        assert_eq!(users_table.indexes().len(), 1);
        let email_index = users_table.get_index("users_email_idx").expect("index");
        assert_eq!(email_index.name(), "users_email_idx");
        assert_eq!(email_index.columns(), ["email"]);
        assert!(email_index.unique());
        let pk = users_table.primary_key().expect("primary key");
        assert_eq!(pk.columns(), &["id".to_string()]);
        assert!(!pk.inferred());

        connection.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_metadata_views_foreign_keys_defaults_indexes_and_schemas() -> Result<()> {
        let driver = crate::Driver;
        let mut connection = driver.connect(DATABASE_URL).await?;

        let _ = connection
            .execute("CREATE SCHEMA secondary_schema", ())
            .await?;
        let _ = connection
            .execute(
                "CREATE TABLE parents ( \
                    id INTEGER PRIMARY KEY, \
                    code VARCHAR NOT NULL DEFAULT 'default_code', \
                    tag VARCHAR \
                )",
                (),
            )
            .await?;
        let _ = connection
            .execute(
                "CREATE INDEX parents_code_tag_idx ON parents (code, tag)",
                (),
            )
            .await?;
        let _ = connection
            .execute(
                "CREATE TABLE children ( \
                    id INTEGER, \
                    sub_id INTEGER, \
                    parent_id INTEGER REFERENCES parents(id), \
                    PRIMARY KEY (id, sub_id) \
                )",
                (),
            )
            .await?;
        let _ = connection
            .execute(
                "CREATE VIEW parent_summary AS SELECT id, code, tag FROM parents",
                (),
            )
            .await?;

        let metadata = connection.metadata().await?;
        let catalog = metadata.current_catalog().expect("catalog");
        assert!(catalog.schemas().len() >= 2);
        let schema = catalog.current_schema().expect("schema");

        let parents = schema.get("parents").expect("parents");
        let code_col = parents.get_column("code").expect("code");
        assert!(code_col.not_null());
        assert!(code_col.default().is_some());
        let idx = parents.get_index("parents_code_tag_idx").expect("idx");
        assert!(!idx.unique());
        assert_eq!(idx.columns(), &["code".to_string(), "tag".to_string()]);

        let children = schema.get("children").expect("children");
        let pk = children.primary_key().expect("pk");
        assert_eq!(pk.columns(), &["id".to_string(), "sub_id".to_string()]);
        assert_eq!(children.foreign_keys().len(), 1);

        // Composite foreign key preserves all columns in aligned order
        let _ = connection
            .execute(
                "CREATE TABLE comp_parent (a INTEGER, b INTEGER, PRIMARY KEY (a, b))",
                (),
            )
            .await?;
        let _ = connection
            .execute(
                "CREATE TABLE comp_child (x INTEGER, y INTEGER, FOREIGN KEY (x, y) REFERENCES comp_parent(a, b))",
                (),
            )
            .await?;
        let meta2 = connection.metadata().await?;
        let schema2 = meta2
            .current_catalog()
            .and_then(|c| c.current_schema())
            .expect("schema2");
        let comp_child = schema2.get("comp_child").expect("comp_child");
        assert_eq!(comp_child.foreign_keys().len(), 1);
        let fk = comp_child.foreign_keys().next().expect("fk");
        assert_eq!(fk.columns(), &["x".to_string(), "y".to_string()]);
        assert_eq!(fk.referenced_table(), "comp_parent");
        assert_eq!(fk.referenced_columns(), &["a".to_string(), "b".to_string()]);

        let view = schema.get_view("parent_summary").expect("view");
        assert_eq!(view.columns().len(), 3);
        assert!(view.get_column("id").is_some());
        assert!(view.get_column("code").is_some());
        assert!(view.get_column("tag").is_some());

        connection.close().await?;
        Ok(())
    }

    fn mock_metadata_query_tables_and_views(sql: &str) -> Option<rsql_driver::MemoryQueryResult> {
        use rsql_driver::{MemoryQueryResult, Value};
        let cols5 = vec![
            "table_name".to_string(),
            "column_name".to_string(),
            "data_type".to_string(),
            "is_nullable".to_string(),
            "column_default".to_string(),
        ];
        if sql.contains("current_catalog") {
            Some(MemoryQueryResult::new(
                vec!["catalog_name".to_string(), "current_catalog".to_string()],
                vec![vec![Value::String("mem".to_string()), Value::Bool(true)]],
            ))
        } else if sql.contains("current_schema") && sql.contains("information_schema.schemata") {
            Some(MemoryQueryResult::new(
                vec!["schema_name".to_string(), "current_schema".to_string()],
                vec![vec![Value::String("main".to_string()), Value::Bool(true)]],
            ))
        } else if sql.contains("table_type = 'VIEW'") {
            Some(MemoryQueryResult::new(
                cols5,
                vec![
                    vec![
                        Value::I64(2),
                        Value::String("v1".to_string()),
                        Value::String("INT".to_string()),
                        Value::String("YES".to_string()),
                        Value::Null,
                    ],
                    vec![
                        Value::I64(2),
                        Value::String("v2".to_string()),
                        Value::String("VARCHAR".to_string()),
                        Value::String("NO".to_string()),
                        Value::Null,
                    ],
                ],
            ))
        } else if sql.contains("information_schema.columns") {
            Some(MemoryQueryResult::new(
                cols5,
                vec![
                    vec![
                        Value::I64(1),
                        Value::String("c1".to_string()),
                        Value::String("INT".to_string()),
                        Value::String("NO".to_string()),
                        Value::Null,
                    ],
                    vec![
                        Value::I64(1),
                        Value::String("c2".to_string()),
                        Value::String("INT".to_string()),
                        Value::String("YES".to_string()),
                        Value::Null,
                    ],
                ],
            ))
        } else {
            None
        }
    }

    fn mock_metadata_query_constraints(sql: &str) -> rsql_driver::MemoryQueryResult {
        use rsql_driver::{MemoryQueryResult, Value};
        if sql.contains("duckdb_indexes()") {
            MemoryQueryResult::new(
                vec![
                    "table_name".to_string(),
                    "index_name".to_string(),
                    "sql".to_string(),
                    "is_unique".to_string(),
                ],
                vec![
                    vec![
                        Value::I64(1),
                        Value::String("skip_idx".to_string()),
                        Value::String("CREATE INDEX i ON t (c1)".to_string()),
                        Value::Null,
                    ],
                    vec![
                        Value::I64(1),
                        Value::String("num_idx".to_string()),
                        Value::I64(123),
                        Value::Bool(true),
                    ],
                    vec![
                        Value::String("ghost_table".to_string()),
                        Value::String("ghost_idx".to_string()),
                        Value::String("CREATE INDEX g ON ghost (a)".to_string()),
                        Value::Bool(false),
                    ],
                ],
            )
        } else if sql.contains("tc.constraint_type = 'PRIMARY KEY'") {
            MemoryQueryResult::new(
                vec![
                    "table_name".to_string(),
                    "constraint_name".to_string(),
                    "column_name".to_string(),
                ],
                vec![
                    vec![
                        Value::String("ghost_table".to_string()),
                        Value::String("pk_ghost".to_string()),
                        Value::String("id".to_string()),
                    ],
                    vec![
                        Value::I64(1),
                        Value::String("pk_1".to_string()),
                        Value::String("c1".to_string()),
                    ],
                    vec![
                        Value::I64(1),
                        Value::String("pk_1".to_string()),
                        Value::String("c2".to_string()),
                    ],
                ],
            )
        } else {
            MemoryQueryResult::new(
                vec![
                    "table_name".to_string(),
                    "constraint_name".to_string(),
                    "column_name".to_string(),
                    "referenced_table_name".to_string(),
                    "referenced_column_name".to_string(),
                ],
                vec![
                    vec![
                        Value::String("ghost_table".to_string()),
                        Value::String("fk_ghost".to_string()),
                        Value::String("c1".to_string()),
                        Value::String("1".to_string()),
                        Value::String("c1".to_string()),
                    ],
                    vec![
                        Value::I64(1),
                        Value::I64(99),
                        Value::String("c1".to_string()),
                        Value::String("1".to_string()),
                        Value::String("c1".to_string()),
                    ],
                    vec![
                        Value::I64(1),
                        Value::I64(99),
                        Value::String("c2".to_string()),
                        Value::String("1".to_string()),
                        Value::String("c2".to_string()),
                    ],
                ],
            )
        }
    }

    #[tokio::test]
    async fn test_metadata_non_string_and_duplicate_fallback_paths() -> Result<()> {
        use rsql_driver::MockConnection;

        let mut mock = MockConnection::new();
        mock.expect_query().returning(|sql, _params| {
            let result = mock_metadata_query_tables_and_views(sql)
                .unwrap_or_else(|| mock_metadata_query_constraints(sql));
            Ok(Box::pin(result))
        });

        let metadata = get_metadata(&mut mock).await?;
        let schema = metadata
            .current_catalog()
            .expect("catalog")
            .current_schema()
            .expect("schema");
        let table = schema.get("1").expect("table 1");
        assert_eq!(table.columns().len(), 2);
        assert_eq!(table.indexes().len(), 1);
        assert!(table.primary_key().is_some());
        assert_eq!(table.foreign_keys().len(), 1);
        let view = schema.get_view("2").expect("view 2");
        assert_eq!(view.columns().len(), 2);
        Ok(())
    }

    #[test]
    fn test_parse_index_columns_quoted_parens_and_sort_modifiers() {
        assert_eq!(
            parse_index_columns(
                r#"CREATE INDEX "idx(1)" ON "tbl(a)" (col1 DESC NULLS LAST, "col(2)" ASC NULLS FIRST, col3 asc)"#
            ),
            vec!["col1", "col(2)", "col3"]
        );
    }
}
