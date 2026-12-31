use crate::commands::Error::InvalidOption;
use crate::commands::{CommandOptions, LoopCondition, Result, ShellCommand};
use async_trait::async_trait;
use rsql_drivers::{Catalog, Column, ForeignKey, Index, PrimaryKey, Schema, Table, View};
use rsql_formatters::Highlighter;
use rust_i18n::t;
use serde::Serialize;
use sqlparser::dialect::{BigQueryDialect, ClickHouseDialect, Dialect, MsSqlDialect, MySqlDialect};

/// Export the current schema (or a single table/view) as JSON or SQL DDL.
#[derive(Debug, Default)]
pub struct Command;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ExportMode {
    Ddl,
    Json,
}

#[derive(Debug, Serialize)]
struct SchemaExport<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    catalog: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    schema: Option<&'a str>,
    tables: Vec<TableExport<'a>>,
    views: Vec<ViewExport<'a>>,
}

#[derive(Debug, Serialize)]
struct TableExport<'a> {
    name: &'a str,
    columns: Vec<ColumnExport<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    primary_key: Option<PrimaryKeyExport<'a>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    foreign_keys: Vec<ForeignKeyExport<'a>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    indexes: Vec<IndexExport<'a>>,
}

#[derive(Debug, Serialize)]
struct ViewExport<'a> {
    name: &'a str,
    columns: Vec<ColumnExport<'a>>,
}

#[derive(Debug, Serialize)]
struct ColumnExport<'a> {
    name: &'a str,
    data_type: &'a str,
    not_null: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    default: Option<&'a str>,
}

#[derive(Debug, Serialize)]
struct PrimaryKeyExport<'a> {
    name: &'a str,
    columns: &'a [String],
    inferred: bool,
}

#[derive(Debug, Serialize)]
struct ForeignKeyExport<'a> {
    name: &'a str,
    columns: &'a [String],
    referenced_table: &'a str,
    referenced_columns: &'a [String],
    inferred: bool,
}

#[derive(Debug, Serialize)]
struct IndexExport<'a> {
    name: &'a str,
    columns: &'a [String],
    unique: bool,
}

impl<'a> From<&'a Column> for ColumnExport<'a> {
    fn from(column: &'a Column) -> Self {
        Self {
            name: column.name(),
            data_type: column.data_type(),
            not_null: column.not_null(),
            default: column.default(),
        }
    }
}

impl<'a> From<&'a PrimaryKey> for PrimaryKeyExport<'a> {
    fn from(pk: &'a PrimaryKey) -> Self {
        Self {
            name: pk.name(),
            columns: pk.columns(),
            inferred: pk.inferred(),
        }
    }
}

impl<'a> From<&'a ForeignKey> for ForeignKeyExport<'a> {
    fn from(fk: &'a ForeignKey) -> Self {
        Self {
            name: fk.name(),
            columns: fk.columns(),
            referenced_table: fk.referenced_table(),
            referenced_columns: fk.referenced_columns(),
            inferred: fk.inferred(),
        }
    }
}

impl<'a> From<&'a Index> for IndexExport<'a> {
    fn from(index: &'a Index) -> Self {
        Self {
            name: index.name(),
            columns: index.columns(),
            unique: index.unique(),
        }
    }
}

impl<'a> From<&'a Table> for TableExport<'a> {
    fn from(table: &'a Table) -> Self {
        Self {
            name: table.name(),
            columns: table.columns().map(ColumnExport::from).collect(),
            primary_key: table.primary_key().map(PrimaryKeyExport::from),
            foreign_keys: table.foreign_keys().map(ForeignKeyExport::from).collect(),
            indexes: table.indexes().map(IndexExport::from).collect(),
        }
    }
}

impl<'a> From<&'a View> for ViewExport<'a> {
    fn from(view: &'a View) -> Self {
        Self {
            name: view.name(),
            columns: view.columns().map(ColumnExport::from).collect(),
        }
    }
}

/// Returns `true` if `format` is a JSON-family output format.
#[must_use]
pub(crate) fn is_json_format(format: &str) -> bool {
    matches!(format, "json" | "jsonl" | "columnar")
}

/// `Send`-safe SQL dialect quoting and pagination style extracted from a [`Dialect`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DialectStyle {
    /// `BigQuery` backtick quoting (escaping `` ` `` as `` \` ``) with `LIMIT`.
    BigQuery,
    /// `ClickHouse` double-quote quoting (escaping `\` and `"`) with `LIMIT`.
    ClickHouse,
    /// `MySQL`/`MariaDB` backtick quoting with `LIMIT`.
    MySql,
    /// SQL Server bracket quoting with `TOP`.
    MsSql,
    /// Standard SQL double-quote quoting with `LIMIT`.
    Standard,
}

impl DialectStyle {
    /// Extracts the [`DialectStyle`] from a `sqlparser` [`Dialect`].
    #[must_use]
    pub(crate) fn from_dialect(dialect: &dyn Dialect) -> Self {
        if dialect.is::<BigQueryDialect>() {
            Self::BigQuery
        } else if dialect.is::<ClickHouseDialect>() {
            Self::ClickHouse
        } else if dialect.is::<MsSqlDialect>() {
            Self::MsSql
        } else if dialect.is::<MySqlDialect>()
            || (dialect.is_delimited_identifier_start('`')
                && !dialect.is_delimited_identifier_start('"'))
        {
            Self::MySql
        } else {
            Self::Standard
        }
    }

    /// Quotes a SQL identifier using this dialect's quoting convention.
    #[must_use]
    pub(crate) fn quote_identifier(self, identifier: &str) -> String {
        match self {
            Self::BigQuery => format!("`{}`", identifier.replace('\\', "\\\\").replace('`', "\\`")),
            Self::ClickHouse => {
                format!(
                    "\"{}\"",
                    identifier.replace('\\', "\\\\").replace('"', "\\\"")
                )
            }
            Self::MySql => format!("`{}`", identifier.replace('`', "``")),
            Self::MsSql => format!("[{}]", identifier.replace(']', "]]")),
            Self::Standard => format!("\"{}\"", identifier.replace('"', "\"\"")),
        }
    }

    /// Formats a table reference, qualifying it with `schema_name` when appropriate for the
    /// dialect and schema (for example, non-default schemas or `BigQuery` datasets).
    #[must_use]
    pub(crate) fn qualify_table(self, schema_name: Option<&str>, table_name: &str) -> String {
        let quoted_table = self.quote_identifier(table_name);
        let Some(schema) = schema_name.filter(|s| !s.is_empty()) else {
            return quoted_table;
        };
        let should_qualify = match self {
            Self::BigQuery => true,
            Self::ClickHouse | Self::MySql | Self::MsSql | Self::Standard => !matches!(
                schema.to_ascii_lowercase().as_str(),
                "default" | "main" | "public" | "dynamodb" | "polars"
            ),
        };
        if should_qualify {
            format!("{}.{quoted_table}", self.quote_identifier(schema))
        } else {
            quoted_table
        }
    }

    /// Returns `true` if this dialect uses `SELECT TOP N` instead of `LIMIT N`.
    #[must_use]
    pub(crate) const fn uses_top_clause(self) -> bool {
        matches!(self, Self::MsSql)
    }
}

/// Quotes a SQL identifier according to the active [`Dialect`].
#[must_use]
pub(crate) fn quote_identifier(dialect: &dyn Dialect, identifier: &str) -> String {
    DialectStyle::from_dialect(dialect).quote_identifier(identifier)
}

/// Renders SQL DDL statements for the given tables and views.
#[must_use]
pub(crate) fn render_ddl(dialect: &dyn Dialect, tables: &[&Table], views: &[&View]) -> String {
    let mut blocks = Vec::new();

    for table in tables {
        let mut lines = Vec::new();
        for column in table.columns() {
            let mut definition = format!(
                "  {} {}",
                quote_identifier(dialect, column.name()),
                column.data_type()
            );
            if column.not_null() {
                definition.push_str(" NOT NULL");
            }
            if let Some(default) = column.default()
                && !default.is_empty()
            {
                definition.push_str(" DEFAULT ");
                definition.push_str(default);
            }
            lines.push(definition);
        }

        if let Some(pk) = table.primary_key() {
            let pk_cols = pk
                .columns()
                .iter()
                .map(|col| quote_identifier(dialect, col))
                .collect::<Vec<_>>()
                .join(", ");
            let comment = if pk.inferred() { " /* inferred */" } else { "" };
            lines.push(format!("  PRIMARY KEY ({pk_cols}){comment}"));
        }

        for fk in table.foreign_keys() {
            let local_cols = fk
                .columns()
                .iter()
                .map(|col| quote_identifier(dialect, col))
                .collect::<Vec<_>>()
                .join(", ");
            let ref_cols = fk
                .referenced_columns()
                .iter()
                .map(|col| quote_identifier(dialect, col))
                .collect::<Vec<_>>()
                .join(", ");
            let comment = if fk.inferred() { " /* inferred */" } else { "" };
            lines.push(format!(
                "  FOREIGN KEY ({local_cols}) REFERENCES {} ({ref_cols}){comment}",
                quote_identifier(dialect, fk.referenced_table())
            ));
        }

        let mut statements = vec![format!(
            "CREATE TABLE {} (\n{}\n);",
            quote_identifier(dialect, table.name()),
            lines.join(",\n")
        )];

        for index in table.indexes() {
            let unique = if index.unique() { "UNIQUE " } else { "" };
            let index_cols = index
                .columns()
                .iter()
                .map(|col| quote_identifier(dialect, col))
                .collect::<Vec<_>>()
                .join(", ");
            statements.push(format!(
                "CREATE {unique}INDEX {} ON {} ({index_cols});",
                quote_identifier(dialect, index.name()),
                quote_identifier(dialect, table.name())
            ));
        }

        blocks.push(statements.join("\n"));
    }

    for view in views {
        let cols = view
            .columns()
            .map(|col| {
                if col.not_null() {
                    format!("{} {} NOT NULL", col.name(), col.data_type())
                } else {
                    format!("{} {}", col.name(), col.data_type())
                }
            })
            .collect::<Vec<_>>()
            .join(", ");
        let comment_body = sanitize_sql_line_comment(&format!("{} ({cols})", view.name()));
        blocks.push(format!("-- VIEW {comment_body}"));
    }

    blocks.join("\n\n")
}

fn sanitize_sql_line_comment(input: &str) -> String {
    input
        .chars()
        .map(|ch| match ch {
            '\r' | '\n' | '\u{0085}' | '\u{2028}' | '\u{2029}' => ' ',
            other => other,
        })
        .collect()
}

#[async_trait]
impl ShellCommand for Command {
    fn name(&self, locale: &str) -> String {
        t!("schema_command", locale = locale).to_string()
    }

    fn args(&self, locale: &str) -> String {
        t!("schema_argument", locale = locale).to_string()
    }

    fn description(&self, locale: &str) -> String {
        t!("schema_description", locale = locale).to_string()
    }

    async fn execute<'a>(&self, options: CommandOptions<'a>) -> Result<LoopCondition> {
        let configuration = options.configuration;
        let output = options.output;
        let locale = configuration.locale.as_str();

        let mut explicit_mode: Option<ExportMode> = None;
        let mut object_filter: Option<&str> = None;

        for arg in options.input.iter().skip(1) {
            match arg.as_str() {
                "--json" => explicit_mode = Some(ExportMode::Json),
                "--ddl" => explicit_mode = Some(ExportMode::Ddl),
                other if other.starts_with("--") => {
                    return Err(InvalidOption {
                        command_name: self.name(locale),
                        option: other.to_string(),
                    });
                }
                name if object_filter.is_none() => object_filter = Some(name),
                extra => {
                    return Err(InvalidOption {
                        command_name: self.name(locale),
                        option: extra.to_string(),
                    });
                }
            }
        }

        let mode = explicit_mode.unwrap_or_else(|| {
            if is_json_format(configuration.results_format.as_str()) {
                ExportMode::Json
            } else {
                ExportMode::Ddl
            }
        });

        let metadata = options.connection.metadata().await?;
        let dialect = options.connection.dialect();
        let catalog = metadata.current_catalog();
        let schema = catalog.and_then(|c| c.current_schema());

        let (tables, views): (Vec<&Table>, Vec<&View>) = if let Some(target) = object_filter {
            let found_table = schema.and_then(|s| s.get(target));
            let found_view = if found_table.is_none() {
                schema.and_then(|s| s.get_view(target))
            } else {
                None
            };
            if found_table.is_none() && found_view.is_none() {
                return Err(InvalidOption {
                    command_name: self.name(locale),
                    option: target.to_string(),
                });
            }
            (
                found_table.into_iter().collect(),
                found_view.into_iter().collect(),
            )
        } else {
            (
                schema.map_or_else(Vec::new, |s| s.tables().collect()),
                schema.map_or_else(Vec::new, |s| s.views().collect()),
            )
        };

        let formatter_options = configuration.get_formatter_options();
        match mode {
            ExportMode::Json => {
                let export = SchemaExport {
                    catalog: catalog.map(Catalog::name),
                    schema: schema.map(Schema::name),
                    tables: tables.into_iter().map(TableExport::from).collect(),
                    views: views.into_iter().map(ViewExport::from).collect(),
                };
                let json = if matches!(configuration.results_format.as_str(), "columnar" | "jsonl")
                {
                    serde_json::to_string(&export)?
                } else {
                    serde_json::to_string_pretty(&export)?
                };
                let highlighter = Highlighter::for_output(&formatter_options, "json", output);
                writeln!(output, "{}", highlighter.highlight(&json)?)?;
            }
            ExportMode::Ddl => {
                let ddl = render_ddl(dialect.as_ref(), &tables, &views);
                if !ddl.is_empty() {
                    let highlighter = Highlighter::for_output(&formatter_options, "sql", output);
                    writeln!(output, "{}", highlighter.highlight(&ddl)?)?;
                }
            }
        }

        Ok(LoopCondition::Continue)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::{CommandManager, CommandOptions};
    use crate::writers::Output;
    use rsql_core::Configuration;
    use rsql_driver::Catalog;
    use rsql_drivers::{Column, ForeignKey, Index, Metadata, MockConnection, PrimaryKey, Schema};
    use rsql_formatters::FormatterManager;
    use rustyline::history::DefaultHistory;

    fn sample_metadata() -> Metadata {
        let mut metadata = Metadata::default();
        let mut catalog = Catalog::new("main", true);
        let mut schema = Schema::new("public", true);

        let mut users = Table::new("users");
        users.add_column(Column::new("id", "INTEGER", true, None));
        users.add_column(Column::new("email", "TEXT", true, None));
        users.add_column(Column::new("org_id", "INTEGER", false, None));
        users.set_primary_key(PrimaryKey::new("users_pkey", vec!["id"], false));
        users.add_foreign_key(ForeignKey::new(
            "fk_users_org",
            vec!["org_id"],
            "organizations",
            vec!["id"],
            true,
        ));
        users.add_index(Index::new("users_email_idx", vec!["email"], true));
        schema.add(users);

        let mut view = View::new("active_users");
        view.add_column(Column::new("id", "INTEGER", true, None));
        schema.add_view(view);

        catalog.add(schema);
        metadata.add(catalog);
        metadata
    }

    #[tokio::test]
    async fn test_schema_exports_json_when_json_format() -> Result<()> {
        let metadata = sample_metadata();
        let mut connection = MockConnection::new();
        connection
            .expect_metadata()
            .returning(move || Ok(metadata.clone()));
        let mut configuration = Configuration {
            color: false,
            results_format: "json".to_string(),
            ..Default::default()
        };
        let mut output = Output::default();
        let options = CommandOptions {
            configuration: &mut configuration,
            command_manager: &CommandManager::default(),
            formatter_manager: &FormatterManager::default(),
            connection: &mut connection,
            history: &DefaultHistory::new(),
            input: vec![".schema".to_string()],
            output: &mut output,
        };

        let result = Command.execute(options).await?;
        assert_eq!(result, LoopCondition::Continue);

        let parsed: serde_json::Value = serde_json::from_str(&output.to_string())?;
        assert_eq!(parsed["catalog"], "main");
        assert_eq!(parsed["schema"], "public");
        assert_eq!(parsed["tables"][0]["name"], "users");
        assert_eq!(parsed["tables"][0]["primary_key"]["columns"][0], "id");
        assert_eq!(
            parsed["tables"][0]["foreign_keys"][0]["referenced_table"],
            "organizations"
        );
        assert_eq!(parsed["tables"][0]["foreign_keys"][0]["inferred"], true);
        assert_eq!(parsed["views"][0]["name"], "active_users");
        Ok(())
    }

    #[tokio::test]
    async fn test_schema_exports_ddl_by_default_in_table_format() -> Result<()> {
        let metadata = sample_metadata();
        let mut connection = MockConnection::new();
        connection
            .expect_metadata()
            .returning(move || Ok(metadata.clone()));
        let mut configuration = Configuration {
            color: false,
            results_format: "psql".to_string(),
            ..Default::default()
        };
        let mut output = Output::default();
        let options = CommandOptions {
            configuration: &mut configuration,
            command_manager: &CommandManager::default(),
            formatter_manager: &FormatterManager::default(),
            connection: &mut connection,
            history: &DefaultHistory::new(),
            input: vec![".schema".to_string()],
            output: &mut output,
        };

        Command.execute(options).await?;
        let text = output.to_string();
        assert!(text.contains(r#"CREATE TABLE "users""#));
        assert!(text.contains(r#"PRIMARY KEY ("id")"#));
        assert!(text.contains(
            r#"FOREIGN KEY ("org_id") REFERENCES "organizations" ("id") /* inferred */"#
        ));
        assert!(text.contains(r#"CREATE UNIQUE INDEX "users_email_idx" ON "users" ("email");"#));
        assert!(text.contains("-- VIEW active_users (id INTEGER NOT NULL)"));
        Ok(())
    }

    #[tokio::test]
    async fn test_schema_filter_single_table_and_flag_override() -> Result<()> {
        let metadata = sample_metadata();
        let mut connection = MockConnection::new();
        connection
            .expect_metadata()
            .returning(move || Ok(metadata.clone()));
        let mut configuration = Configuration {
            color: false,
            results_format: "json".to_string(),
            ..Default::default()
        };
        let mut output = Output::default();
        let options = CommandOptions {
            configuration: &mut configuration,
            command_manager: &CommandManager::default(),
            formatter_manager: &FormatterManager::default(),
            connection: &mut connection,
            history: &DefaultHistory::new(),
            input: vec![
                ".schema".to_string(),
                "users".to_string(),
                "--ddl".to_string(),
            ],
            output: &mut output,
        };

        Command.execute(options).await?;
        let text = output.to_string();
        assert!(text.contains(r#"CREATE TABLE "users""#));
        assert!(!text.contains("active_users"));
        Ok(())
    }

    #[tokio::test]
    async fn test_schema_unknown_object_returns_error() {
        let metadata = sample_metadata();
        let mut connection = MockConnection::new();
        connection
            .expect_metadata()
            .returning(move || Ok(metadata.clone()));
        let mut configuration = Configuration::default();
        let options = CommandOptions {
            configuration: &mut configuration,
            command_manager: &CommandManager::default(),
            formatter_manager: &FormatterManager::default(),
            connection: &mut connection,
            history: &DefaultHistory::new(),
            input: vec![".schema".to_string(), "missing".to_string()],
            output: &mut Output::default(),
        };

        assert!(Command.execute(options).await.is_err());
    }

    #[tokio::test]
    async fn test_schema_dialects_ddl_details_and_flags() {
        assert_ne!(Command.args("en"), "");
        assert_ne!(Command.description("en"), "");
        assert_eq!(
            DialectStyle::from_dialect(&MySqlDialect {}).quote_identifier("a`b"),
            "`a``b`"
        );
        assert_eq!(
            DialectStyle::from_dialect(&MsSqlDialect {}).quote_identifier("a]b"),
            "[a]]b]"
        );
        assert!(DialectStyle::MsSql.uses_top_clause());
        assert!(!DialectStyle::MySql.uses_top_clause());

        let mut table = Table::new("items");
        table.add_column(Column::new("id", "INT", true, Some("0")));
        table.set_primary_key(PrimaryKey::new("pk", vec!["id"], true));
        table.add_index(Index::new("idx_id", vec!["id"], false));
        let mut view = View::new("items_v");
        view.add_column(Column::new("id", "INT", false, None));
        let no_key = Table::new("unkeyed");
        let simple = render_ddl(&sqlparser::dialect::GenericDialect {}, &[&no_key], &[]);
        assert!(!simple.contains("PRIMARY KEY"));
        let ddl = render_ddl(&sqlparser::dialect::GenericDialect {}, &[&table], &[&view]);
        assert!(ddl.contains("DEFAULT 0"));
        assert!(ddl.contains("/* inferred */"));
        assert!(ddl.contains("CREATE INDEX"));
        assert!(ddl.contains("-- VIEW items_v (id INT)"));

        let metadata = sample_metadata();
        let mut connection = MockConnection::new();
        connection
            .expect_metadata()
            .returning(move || Ok(metadata.clone()));

        // --json with columnar format + view filter
        let mut config = Configuration {
            color: false,
            results_format: "columnar".to_string(),
            ..Default::default()
        };
        let mut out = Output::default();
        Command
            .execute(CommandOptions {
                configuration: &mut config,
                command_manager: &CommandManager::default(),
                formatter_manager: &FormatterManager::default(),
                connection: &mut connection,
                history: &DefaultHistory::new(),
                input: vec![
                    ".schema".to_string(),
                    "--json".to_string(),
                    "active_users".to_string(),
                ],
                output: &mut out,
            })
            .await
            .unwrap();
        assert!(out.to_string().contains("\"active_users\""));

        // Unknown --flag and extra positional arg
        for input in [
            vec![".schema".to_string(), "--unknown".to_string()],
            vec![
                ".schema".to_string(),
                "users".to_string(),
                "extra".to_string(),
            ],
        ] {
            assert!(
                Command
                    .execute(CommandOptions {
                        configuration: &mut config,
                        command_manager: &CommandManager::default(),
                        formatter_manager: &FormatterManager::default(),
                        connection: &mut connection,
                        history: &DefaultHistory::new(),
                        input,
                        output: &mut Output::default(),
                    })
                    .await
                    .is_err()
            );
        }

        // BigQuery identifier quoting escapes backslashes and backticks with backslashes
        let bq = DialectStyle::from_dialect(&BigQueryDialect {});
        assert_eq!(bq.quote_identifier("a`b\\c"), "`a\\`b\\\\c`");
        assert_eq!(
            bq.qualify_table(Some("my_dataset"), "events"),
            "`my_dataset`.`events`"
        );

        // Synthetic "polars" schema (used by Polars-backed file drivers) must not be qualified
        assert_eq!(
            DialectStyle::Standard.qualify_table(Some("polars"), "users"),
            r#""users""#
        );
        assert_eq!(
            DialectStyle::Standard.qualify_table(Some("POLARS"), "users"),
            r#""users""#
        );
        assert_eq!(
            DialectStyle::Standard.qualify_table(Some("analytics"), "users"),
            r#""analytics"."users""#
        );
    }
}
