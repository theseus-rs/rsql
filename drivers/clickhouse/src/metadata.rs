use rsql_driver::{
    Catalog, Column, Connection, ConnectionExt, Index, Metadata, PrimaryKey, QueryResultExt,
    Result, Schema, Table, ValueRef, View,
};

pub async fn get_metadata(connection: &mut dyn Connection) -> Result<Metadata> {
    let mut metadata = Metadata::with_dialect(connection.dialect());

    retrieve_databases(connection, &mut metadata).await?;
    retrieve_tables_and_views(connection, &mut metadata).await?;
    retrieve_columns(connection, &mut metadata).await?;
    retrieve_data_skipping_indexes(connection, &mut metadata).await?;

    Ok(metadata)
}

async fn retrieve_databases(
    connection: &mut dyn Connection,
    metadata: &mut Metadata,
) -> Result<()> {
    let query = "SELECT name, name = currentDatabase() FROM system.databases ORDER BY name";
    let mut result = connection.query(query, ()).await?;

    while let Some(row) = result.next().await? {
        if let Ok(ValueRef::Str(name)) = row.get_ref(0) {
            let is_current = match row.get_ref(1) {
                Ok(ValueRef::Bool(v)) => v,
                Ok(ValueRef::U8(v)) => v != 0,
                Ok(ValueRef::I64(v)) => v != 0,
                _ => name == "default",
            };
            let mut catalog = Catalog::new(name, is_current);
            catalog.add(Schema::new("default", true));
            metadata.add(catalog);
        }
    }

    Ok(())
}

fn is_view_engine(engine: &str) -> bool {
    matches!(
        engine,
        "View" | "MaterializedView" | "LiveView" | "WindowView"
    )
}

fn split_top_level_commas(expr: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut active_quote: Option<u8> = None;
    let mut start = 0usize;
    let bytes = expr.as_bytes();
    let mut idx = 0usize;

    while let Some(&b) = bytes.get(idx) {
        if let Some(quote) = active_quote {
            if b == b'\\' && idx + 1 < bytes.len() {
                idx += 2;
                continue;
            }
            if b == quote {
                if bytes.get(idx + 1) == Some(&quote) {
                    idx += 2;
                    continue;
                }
                active_quote = None;
            }
            idx += 1;
            continue;
        }
        match b {
            b'\'' | b'`' | b'"' => active_quote = Some(b),
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            b',' if depth == 0 => {
                if let Some(slice) = expr.get(start..idx) {
                    let trimmed = slice.trim();
                    if !trimmed.is_empty() {
                        parts.push(trimmed.to_string());
                    }
                }
                start = idx + 1;
            }
            _ => {}
        }
        idx += 1;
    }
    if let Some(tail) = expr.get(start..) {
        let trimmed = tail.trim();
        if !trimmed.is_empty() {
            parts.push(trimmed.to_string());
        }
    }
    parts
}

async fn retrieve_tables_and_views(
    connection: &mut dyn Connection,
    metadata: &mut Metadata,
) -> Result<()> {
    let query = "SELECT database, name, engine, primary_key \
        FROM system.tables \
        ORDER BY database, name";
    let mut result = connection.query(query, ()).await?;

    while let Some(row) = result.next().await? {
        let (
            Ok(ValueRef::Str(database)),
            Ok(ValueRef::Str(name)),
            Ok(ValueRef::Str(engine)),
            primary_key_expr,
        ) = (
            row.get_ref(0),
            row.get_ref(1),
            row.get_ref(2),
            row.get_ref(3),
        )
        else {
            continue;
        };

        let Some(schema) = metadata
            .get_mut(database)
            .and_then(|catalog| catalog.get_mut("default"))
        else {
            continue;
        };

        if is_view_engine(engine) {
            schema.add_view(View::new(name));
            continue;
        }

        let mut table = Table::new(name);
        if let Ok(ValueRef::Str(pk_expr)) = primary_key_expr {
            let pk_columns = split_top_level_commas(pk_expr);
            if !pk_columns.is_empty() {
                table.set_primary_key(PrimaryKey::new(
                    "PRIMARY".to_string(),
                    pk_columns.clone(),
                    false,
                ));
                // ClickHouse MergeTree primary keys are sparse ordering indexes, not uniqueness constraints.
                table.add_index(Index::new("PRIMARY".to_string(), pk_columns, false));
            }
        }
        schema.add(table);
    }

    Ok(())
}

async fn retrieve_columns(connection: &mut dyn Connection, metadata: &mut Metadata) -> Result<()> {
    let query = "SELECT database, table, name, type, default_expression \
        FROM system.columns \
        ORDER BY database, table, position";
    let mut result = connection.query(query, ()).await?;

    while let Some(row) = result.next().await? {
        let (Ok(ValueRef::Str(database)), Ok(ValueRef::Str(table_name)), Ok(ValueRef::Str(name))) =
            (row.get_ref(0), row.get_ref(1), row.get_ref(2))
        else {
            continue;
        };

        let data_type = match row.get_ref(3) {
            Ok(ValueRef::Str(type_string)) => type_string,
            _ => "String",
        };
        let is_nullable =
            data_type.starts_with("Nullable(") || data_type.starts_with("LowCardinality(Nullable(");
        let default_value = match row.get_ref(4) {
            Ok(ValueRef::Str(default_expr)) if !default_expr.is_empty() => Some(default_expr),
            _ => None,
        };

        let Some(schema) = metadata
            .get_mut(database)
            .and_then(|catalog| catalog.get_mut("default"))
        else {
            continue;
        };

        let column = Column::new(name, data_type, !is_nullable, default_value);
        if let Some(view) = schema.get_view_mut(table_name) {
            view.add_column(column.clone());
        }
        if let Some(table) = schema.get_mut(table_name) {
            table.add_column(column);
        }
    }

    Ok(())
}

async fn retrieve_data_skipping_indexes(
    connection: &mut dyn Connection,
    metadata: &mut Metadata,
) -> Result<()> {
    let query = "SELECT database, table, name, expr \
        FROM system.data_skipping_indices \
        ORDER BY database, table, name";
    let mut result = connection.query(query, ()).await?;

    while let Some(row) = result.next().await? {
        let (
            Ok(ValueRef::Str(database)),
            Ok(ValueRef::Str(table_name)),
            Ok(ValueRef::Str(index_name)),
            Ok(ValueRef::Str(expr)),
        ) = (
            row.get_ref(0),
            row.get_ref(1),
            row.get_ref(2),
            row.get_ref(3),
        )
        else {
            continue;
        };

        if let Some(table) = metadata
            .get_mut(database)
            .and_then(|catalog| catalog.get_mut("default"))
            .and_then(|schema| schema.get_mut(table_name))
        {
            table.add_index(Index::new(index_name, vec![expr], false));
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::Connection;
    use crate::results::test_helpers::{
        read_http_request, write_header, write_http_response, write_nullable_str,
    };
    use rsql_driver::{Error, Result, TypedConnection};
    use tokio::net::TcpListener;

    fn databases_payload() -> Vec<u8> {
        let mut out = Vec::new();
        write_header(&mut out, &[("name", "Nullable(String)"), ("cur", "UInt8")]);
        write_nullable_str(&mut out, Some("analytics"));
        out.push(0);
        write_nullable_str(&mut out, Some("default"));
        out.push(1);
        write_nullable_str(&mut out, None);
        out.push(0);
        out
    }

    fn tables_payload() -> Vec<u8> {
        let mut out = Vec::new();
        write_header(
            &mut out,
            &[
                ("database", "Nullable(String)"),
                ("name", "Nullable(String)"),
                ("engine", "Nullable(String)"),
                ("primary_key", "Nullable(String)"),
            ],
        );
        // Table with composite primary key
        write_nullable_str(&mut out, Some("default"));
        write_nullable_str(&mut out, Some("users"));
        write_nullable_str(&mut out, Some("MergeTree"));
        write_nullable_str(&mut out, Some("id, tenant_id"));
        // Table with empty primary key
        write_nullable_str(&mut out, Some("default"));
        write_nullable_str(&mut out, Some("events"));
        write_nullable_str(&mut out, Some("MergeTree"));
        write_nullable_str(&mut out, Some(""));
        // View
        write_nullable_str(&mut out, Some("default"));
        write_nullable_str(&mut out, Some("active_users"));
        write_nullable_str(&mut out, Some("View"));
        write_nullable_str(&mut out, None);
        // Table in non-default database
        write_nullable_str(&mut out, Some("analytics"));
        write_nullable_str(&mut out, Some("metrics"));
        write_nullable_str(&mut out, Some("MergeTree"));
        write_nullable_str(&mut out, Some("ts"));
        // Unknown database (skipped)
        write_nullable_str(&mut out, Some("missing_db"));
        write_nullable_str(&mut out, Some("orphan"));
        write_nullable_str(&mut out, Some("MergeTree"));
        write_nullable_str(&mut out, Some("id"));
        // Null database (skipped)
        write_nullable_str(&mut out, None);
        write_nullable_str(&mut out, Some("bad"));
        write_nullable_str(&mut out, Some("MergeTree"));
        write_nullable_str(&mut out, Some(""));
        out
    }

    fn columns_payload() -> Vec<u8> {
        let mut out = Vec::new();
        write_header(
            &mut out,
            &[
                ("database", "Nullable(String)"),
                ("table", "Nullable(String)"),
                ("name", "Nullable(String)"),
                ("type", "Nullable(String)"),
                ("default_expression", "Nullable(String)"),
            ],
        );
        // Non-nullable with default
        write_nullable_str(&mut out, Some("default"));
        write_nullable_str(&mut out, Some("users"));
        write_nullable_str(&mut out, Some("id"));
        write_nullable_str(&mut out, Some("Int64"));
        write_nullable_str(&mut out, Some("0"));
        // Nullable with empty default
        write_nullable_str(&mut out, Some("default"));
        write_nullable_str(&mut out, Some("users"));
        write_nullable_str(&mut out, Some("email"));
        write_nullable_str(&mut out, Some("Nullable(String)"));
        write_nullable_str(&mut out, Some(""));
        // Null type falls back to "String", null default -> None
        write_nullable_str(&mut out, Some("default"));
        write_nullable_str(&mut out, Some("users"));
        write_nullable_str(&mut out, Some("raw_val"));
        write_nullable_str(&mut out, None);
        write_nullable_str(&mut out, None);
        // Columns can outlive the table listing if DDL races metadata discovery.
        for item in ["default", "gone", "id", "Int64", ""] {
            write_nullable_str(&mut out, Some(item));
        }
        // Column on View (populates both view and table)
        write_nullable_str(&mut out, Some("default"));
        write_nullable_str(&mut out, Some("active_users"));
        write_nullable_str(&mut out, Some("id"));
        write_nullable_str(&mut out, Some("Int64"));
        write_nullable_str(&mut out, Some(""));
        // Unknown database (skipped)
        write_nullable_str(&mut out, Some("missing_db"));
        write_nullable_str(&mut out, Some("orphan"));
        write_nullable_str(&mut out, Some("x"));
        write_nullable_str(&mut out, Some("Int32"));
        write_nullable_str(&mut out, Some(""));
        // Null column name (skipped)
        write_nullable_str(&mut out, Some("default"));
        write_nullable_str(&mut out, Some("users"));
        write_nullable_str(&mut out, None);
        write_nullable_str(&mut out, Some("Int32"));
        write_nullable_str(&mut out, Some(""));
        out
    }

    fn skipping_indices_payload() -> Vec<u8> {
        let mut out = Vec::new();
        write_header(
            &mut out,
            &[
                ("database", "Nullable(String)"),
                ("table", "Nullable(String)"),
                ("name", "Nullable(String)"),
                ("expr", "Nullable(String)"),
            ],
        );
        // Valid index
        write_nullable_str(&mut out, Some("default"));
        write_nullable_str(&mut out, Some("users"));
        write_nullable_str(&mut out, Some("idx_email"));
        write_nullable_str(&mut out, Some("email"));
        // Non-existent table (ignored)
        write_nullable_str(&mut out, Some("default"));
        write_nullable_str(&mut out, Some("missing_table"));
        write_nullable_str(&mut out, Some("idx_none"));
        write_nullable_str(&mut out, Some("x"));
        // Null expr (skipped)
        write_nullable_str(&mut out, Some("default"));
        write_nullable_str(&mut out, Some("users"));
        write_nullable_str(&mut out, Some("idx_bad"));
        write_nullable_str(&mut out, None);
        out
    }

    #[tokio::test]
    async fn test_get_metadata_full_mock_server() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;

        let server = tokio::spawn(async move {
            for _ in 0..4 {
                let (mut socket, _) = listener.accept().await.expect("accept");
                let req = read_http_request(&mut socket).await;
                let body = if req.contains("system.databases") {
                    databases_payload()
                } else if req.contains("system.tables") {
                    tables_payload()
                } else if req.contains("system.columns") {
                    columns_payload()
                } else {
                    assert!(req.contains("system.data_skipping_indices"));
                    skipping_indices_payload()
                };
                write_http_response(&mut socket, "200 OK", &body).await;
            }
        });

        let url = format!("clickhouse://127.0.0.1:{}?scheme=http", addr.port());
        let mut conn = Connection::new(&url)?;
        let metadata = conn.metadata().await?;

        assert_eq!(metadata.catalogs().len(), 2);
        let default_catalog = metadata.current_catalog().expect("missing default catalog");
        assert_eq!(default_catalog.name(), "default");
        assert!(default_catalog.current());

        let schema = default_catalog
            .current_schema()
            .expect("missing default schema");
        assert_eq!(schema.name(), "default");

        let users = schema.get("users").expect("missing users table");
        let pk = users.primary_key().expect("missing primary key");
        assert_eq!(pk.name(), "PRIMARY");
        assert_eq!(pk.columns(), &["id", "tenant_id"]);

        let id_col = users.get_column("id").expect("missing id column");
        assert_eq!(id_col.data_type(), "Int64");
        assert!(id_col.not_null());
        assert_eq!(id_col.default(), Some("0"));

        let email_col = users.get_column("email").expect("missing email column");
        assert!(!email_col.not_null());
        assert_eq!(email_col.default(), None);

        let raw_col = users.get_column("raw_val").expect("missing raw_val column");
        assert_eq!(raw_col.data_type(), "String");
        assert!(raw_col.not_null());

        let index_names: Vec<&str> = users.indexes().map(rsql_driver::Index::name).collect();
        assert!(index_names.contains(&"PRIMARY"));
        assert!(index_names.contains(&"idx_email"));

        let events = schema.get("events").expect("missing events table");
        assert!(events.primary_key().is_none());

        let view = schema.get_view("active_users").expect("missing view");
        assert_eq!(view.columns().len(), 1);

        let analytics = metadata
            .get("analytics")
            .expect("missing analytics catalog");
        assert!(!analytics.current());
        assert!(
            analytics
                .get("default")
                .and_then(|s| s.get("metrics"))
                .is_some()
        );

        server.await.map_err(|error| Error::io(error.to_string()))?;
        Ok(())
    }

    #[tokio::test]
    async fn test_get_metadata_http_error() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;

        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let _req = read_http_request(&mut socket).await;
            write_http_response(&mut socket, "500 Internal Server Error", b"db error").await;
        });

        let url = format!("clickhouse://127.0.0.1:{}?scheme=http", addr.port());
        let mut conn = Connection::new(&url)?;
        assert!(conn.metadata().await.is_err());

        server.await.map_err(|error| Error::io(error.to_string()))?;
        Ok(())
    }
}
