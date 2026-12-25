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
    let query = "SELECT name FROM system.databases ORDER BY name";
    let mut result = connection.query(query, &[]).await?;

    while let Some(row) = result.next().await? {
        if let Ok(ValueRef::Str(name)) = row.get_ref(0) {
            let mut catalog = Catalog::new(name, name == "default");
            catalog.add(Schema::new("default", true));
            metadata.add(catalog);
        }
    }

    Ok(())
}

async fn retrieve_tables_and_views(
    connection: &mut dyn Connection,
    metadata: &mut Metadata,
) -> Result<()> {
    let query = "SELECT database, name, engine, primary_key \
        FROM system.tables \
        ORDER BY database, name";
    let mut result = connection.query(query, &[]).await?;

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

        let mut table = Table::new(name);
        if let Ok(ValueRef::Str(pk_expr)) = primary_key_expr {
            let pk_columns: Vec<String> = pk_expr
                .split(',')
                .map(|col| col.trim().to_string())
                .filter(|col| !col.is_empty())
                .collect();
            if !pk_columns.is_empty() {
                table.set_primary_key(PrimaryKey::new(
                    "PRIMARY".to_string(),
                    pk_columns.clone(),
                    false,
                ));
                table.add_index(Index::new("PRIMARY".to_string(), pk_columns, true));
            }
        }
        schema.add(table);

        if engine == "View" {
            schema.add_view(View::new(name));
        }
    }

    Ok(())
}

async fn retrieve_columns(connection: &mut dyn Connection, metadata: &mut Metadata) -> Result<()> {
    let query = "SELECT database, table, name, type, default_expression \
        FROM system.columns \
        ORDER BY database, table, position";
    let mut result = connection.query(query, &[]).await?;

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
        let is_nullable = data_type.starts_with("Nullable(");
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
    let mut result = connection.query(query, &[]).await?;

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
    use rsql_driver::Error::IoError;
    use rsql_driver::{Result, TypedConnection};
    use tokio::net::TcpListener;

    fn databases_payload() -> Vec<u8> {
        let mut out = Vec::new();
        write_header(&mut out, &[("name", "Nullable(String)")]);
        write_nullable_str(&mut out, Some("analytics"));
        write_nullable_str(&mut out, Some("default"));
        write_nullable_str(&mut out, None);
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
                } else if req.contains("system.data_skipping_indices") {
                    skipping_indices_payload()
                } else {
                    Vec::new()
                };
                write_http_response(&mut socket, "200 OK", &body).await;
            }
        });

        let url = format!("clickhouse://127.0.0.1:{}?scheme=http", addr.port());
        let mut conn = Connection::new(&url)?;
        let metadata = conn.metadata().await?;

        assert_eq!(metadata.catalogs().len(), 2);
        let default_catalog = metadata
            .current_catalog()
            .ok_or_else(|| IoError("missing default catalog".to_string()))?;
        assert_eq!(default_catalog.name(), "default");
        assert!(default_catalog.current());

        let schema = default_catalog
            .current_schema()
            .ok_or_else(|| IoError("missing default schema".to_string()))?;
        assert_eq!(schema.name(), "default");

        let users = schema
            .get("users")
            .ok_or_else(|| IoError("missing users table".to_string()))?;
        let pk = users
            .primary_key()
            .ok_or_else(|| IoError("missing primary key".to_string()))?;
        assert_eq!(pk.name(), "PRIMARY");
        assert_eq!(pk.columns(), &["id", "tenant_id"]);

        let id_col = users
            .get_column("id")
            .ok_or_else(|| IoError("missing id column".to_string()))?;
        assert_eq!(id_col.data_type(), "Int64");
        assert!(id_col.not_null());
        assert_eq!(id_col.default(), Some("0"));

        let email_col = users
            .get_column("email")
            .ok_or_else(|| IoError("missing email column".to_string()))?;
        assert!(!email_col.not_null());
        assert_eq!(email_col.default(), None);

        let raw_col = users
            .get_column("raw_val")
            .ok_or_else(|| IoError("missing raw_val column".to_string()))?;
        assert_eq!(raw_col.data_type(), "String");
        assert!(raw_col.not_null());

        let index_names: Vec<&str> = users.indexes().map(rsql_driver::Index::name).collect();
        assert!(index_names.contains(&"PRIMARY"));
        assert!(index_names.contains(&"idx_email"));

        let events = schema
            .get("events")
            .ok_or_else(|| IoError("missing events table".to_string()))?;
        assert!(events.primary_key().is_none());

        let view = schema
            .get_view("active_users")
            .ok_or_else(|| IoError("missing view".to_string()))?;
        assert_eq!(view.columns().len(), 1);

        let analytics = metadata
            .get("analytics")
            .ok_or_else(|| IoError("missing analytics catalog".to_string()))?;
        assert!(!analytics.current());
        assert!(
            analytics
                .get("default")
                .and_then(|s| s.get("metrics"))
                .is_some()
        );

        server.await.map_err(|error| IoError(error.to_string()))?;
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

        server.await.map_err(|error| IoError(error.to_string()))?;
        Ok(())
    }
}
