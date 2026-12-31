use crate::commands::Error::{InvalidOption, MissingArguments};
use crate::commands::schema::{DialectStyle, is_json_format};
use crate::commands::{CommandOptions, LoopCondition, Result, ShellCommand};
use async_trait::async_trait;
use rsql_drivers::{Column, Connection, MemoryQueryResult, QueryResultExt, Row, Value};
use rsql_formatters::{Highlighter, Results, truncate_str};
use rust_i18n::t;
use serde::Serialize;
use std::time::{Duration, Instant};

const DEFAULT_TOP_K: usize = 5;
const MAX_TOP_K: usize = 1_000;
const MAX_TOP_VALUES_CARDINALITY: u64 = 20;

/// Profile column statistics (nulls, cardinality, min/max, and top values) for a table or view.
#[derive(Debug, Default)]
pub struct Command;

#[derive(Debug, Serialize)]
struct TableProfile {
    table: String,
    row_count: u64,
    columns: Vec<ColumnProfile>,
}

#[derive(Debug, Serialize)]
struct ColumnProfile {
    name: String,
    data_type: String,
    null_count: u64,
    null_percent: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    distinct_count: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    min: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    top_values: Vec<TopValue>,
}

#[derive(Debug, Serialize)]
struct TopValue {
    value: String,
    count: u64,
}

fn resolve_profile_target(
    metadata: &rsql_drivers::Metadata,
    object_name: &str,
    command_name: String,
) -> Result<(String, Vec<(String, String)>)> {
    let Some(schema) = metadata.current_catalog_schema() else {
        return Err(InvalidOption {
            command_name,
            option: object_name.to_string(),
        });
    };
    let cols: Vec<&Column> = if let Some(table) = schema.get(object_name) {
        table.columns().collect()
    } else if let Some(view) = schema.get_view(object_name) {
        view.columns().collect()
    } else {
        return Err(InvalidOption {
            command_name,
            option: object_name.to_string(),
        });
    };
    Ok((
        schema.name().to_string(),
        cols.into_iter()
            .map(|c| (c.name().to_string(), c.data_type().to_string()))
            .collect(),
    ))
}

#[async_trait]
impl ShellCommand for Command {
    fn name(&self, locale: &str) -> String {
        t!("profile_command", locale = locale).to_string()
    }

    fn args(&self, locale: &str) -> String {
        t!("profile_argument", locale = locale).to_string()
    }

    fn description(&self, locale: &str) -> String {
        t!("profile_description", locale = locale).to_string()
    }

    async fn execute<'a>(&self, options: CommandOptions<'a>) -> Result<LoopCondition> {
        let start = Instant::now();
        let configuration = options.configuration;
        let output = options.output;
        let locale = configuration.locale.as_str();

        let Some(object_name) = options.input.get(1) else {
            return Err(MissingArguments {
                command_name: self.name(locale),
                arguments: self.args(locale),
            });
        };

        let top_k = match options.input.get(2) {
            Some(raw_k) => {
                let parsed = raw_k.parse::<usize>().map_err(|_error| InvalidOption {
                    command_name: self.name(locale),
                    option: raw_k.clone(),
                })?;
                if parsed > MAX_TOP_K {
                    return Err(InvalidOption {
                        command_name: self.name(locale),
                        option: raw_k.clone(),
                    });
                }
                parsed
            }
            None => DEFAULT_TOP_K,
        };

        let metadata = options.connection.metadata().await?;
        let (schema_name, columns) =
            resolve_profile_target(&metadata, object_name, self.name(locale))?;

        let dialect_style = DialectStyle::from_dialect(options.connection.dialect().as_ref());
        let quoted_table = dialect_style.qualify_table(Some(schema_name.as_str()), object_name);
        let active_timeout = configuration
            .query_timeout
            .filter(|duration| !duration.is_zero());
        let deadline =
            active_timeout.and_then(|duration| tokio::time::Instant::now().checked_add(duration));
        let max_cell_bytes = configuration.results_max_cell_bytes;

        let count_sql = format!("SELECT COUNT(*) FROM {quoted_table}");
        let row_count = query_single_u64(options.connection, &count_sql, active_timeout, deadline)
            .await?
            .unwrap_or(0);

        let mut column_profiles = Vec::with_capacity(columns.len());
        for (column_name, data_type) in columns {
            let profile = profile_column(
                options.connection,
                dialect_style,
                &quoted_table,
                &column_name,
                &data_type,
                row_count,
                top_k,
                max_cell_bytes,
                active_timeout,
                deadline,
            )
            .await?;
            column_profiles.push(profile);
        }

        let table_profile = TableProfile {
            table: object_name.clone(),
            row_count,
            columns: column_profiles,
        };

        let mut formatter_options = configuration.get_formatter_options();
        formatter_options.elapsed = start.elapsed();

        if is_json_format(configuration.results_format.as_str()) {
            let json = if matches!(configuration.results_format.as_str(), "columnar" | "jsonl") {
                serde_json::to_string(&table_profile)?
            } else {
                serde_json::to_string_pretty(&table_profile)?
            };
            let highlighter = Highlighter::for_output(&formatter_options, "json", output);
            writeln!(output, "{}", highlighter.highlight(&json)?)?;
            return Ok(LoopCondition::Continue);
        }

        let mut results = build_profile_table_results(&table_profile);
        let result_format = &configuration.results_format;
        let formatter =
            crate::commands::command::get_formatter(options.formatter_manager, result_format)?;
        formatter
            .format(&formatter_options, &mut results, output)
            .await?;

        Ok(LoopCondition::Continue)
    }
}

fn build_profile_table_results(table_profile: &TableProfile) -> Results<'static> {
    let headers = vec![
        "Column".to_string(),
        "Type".to_string(),
        "Rows".to_string(),
        "Nulls".to_string(),
        "Null %".to_string(),
        "Distinct".to_string(),
        "Min".to_string(),
        "Max".to_string(),
        "Top Values".to_string(),
    ];
    let rows: Vec<Vec<Value>> = table_profile
        .columns
        .iter()
        .map(|col| {
            let top_summary = col
                .top_values
                .iter()
                .map(|tv| format!("{} ({})", tv.value, tv.count))
                .collect::<Vec<_>>()
                .join(", ");
            vec![
                Value::String(col.name.clone()),
                Value::String(col.data_type.clone()),
                Value::U64(table_profile.row_count),
                Value::U64(col.null_count),
                Value::String(format!("{:.1}%", col.null_percent)),
                col.distinct_count.map_or(Value::Null, Value::U64),
                col.min.clone().map_or(Value::Null, Value::String),
                col.max.clone().map_or(Value::Null, Value::String),
                if top_summary.is_empty() {
                    Value::Null
                } else {
                    Value::String(top_summary)
                },
            ]
        })
        .collect();

    Results::Query(Box::pin(MemoryQueryResult::new(headers, rows)))
}

fn is_aggregate_fallback_error(error: &crate::commands::Error) -> bool {
    matches!(
        error,
        crate::commands::Error::DriverError(driver_error)
            if matches!(
                driver_error.kind(),
                rsql_driver::ErrorKind::Query { .. }
                    | rsql_driver::ErrorKind::UnsupportedColumnType { .. }
            )
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "column profiling requires connection, dialect, identifiers, row count, top_k, cell cap, and shared deadline"
)]
async fn profile_column(
    connection: &mut dyn Connection,
    dialect_style: DialectStyle,
    quoted_table: &str,
    column_name: &str,
    data_type: &str,
    row_count: u64,
    top_k: usize,
    max_cell_bytes: usize,
    timeout: Option<Duration>,
    deadline: Option<tokio::time::Instant>,
) -> Result<ColumnProfile> {
    let quoted_col = dialect_style.quote_identifier(column_name);

    let full_sql = format!(
        "SELECT COUNT({quoted_col}), COUNT(DISTINCT {quoted_col}), MIN({quoted_col}), MAX({quoted_col}) FROM {quoted_table}"
    );
    let (non_null, distinct_count, min, max) =
        match query_first_row(connection, &full_sql, timeout, deadline).await {
            Ok(Some(row)) => (
                row.first().and_then(value_to_u64).unwrap_or(0),
                row.get(1).and_then(value_to_u64),
                row.get(2)
                    .and_then(|v| value_to_option_string(v, max_cell_bytes)),
                row.get(3)
                    .and_then(|v| value_to_option_string(v, max_cell_bytes)),
            ),
            Ok(None) => (0, None, None, None),
            Err(error) if is_aggregate_fallback_error(&error) => {
                let distinct_sql = format!(
                    "SELECT COUNT({quoted_col}), COUNT(DISTINCT {quoted_col}) FROM {quoted_table}"
                );
                match query_first_row(connection, &distinct_sql, timeout, deadline).await {
                    Ok(Some(row)) => (
                        row.first().and_then(value_to_u64).unwrap_or(0),
                        row.get(1).and_then(value_to_u64),
                        None,
                        None,
                    ),
                    Ok(None) => (0, None, None, None),
                    Err(error) if is_aggregate_fallback_error(&error) => {
                        let basic_sql = format!("SELECT COUNT({quoted_col}) FROM {quoted_table}");
                        let count = query_single_u64(connection, &basic_sql, timeout, deadline)
                            .await?
                            .unwrap_or(0);
                        (count, None, None, None)
                    }
                    Err(error) => return Err(error),
                }
            }
            Err(error) => return Err(error),
        };

    let null_count = row_count.saturating_sub(non_null);
    let null_percent = if row_count == 0 {
        0.0
    } else {
        #[expect(
            clippy::cast_precision_loss,
            reason = "null percentage is an approximate display statistic"
        )]
        let raw = (null_count as f64 / row_count as f64) * 100.0;
        (raw * 10.0).round() / 10.0
    };

    let mut top_values = Vec::new();
    if top_k > 0
        && let Some(distinct) = distinct_count
        && distinct > 0
        && distinct <= MAX_TOP_VALUES_CARDINALITY
    {
        let top_sql = if dialect_style.uses_top_clause() {
            format!(
                "SELECT TOP {top_k} {quoted_col}, COUNT(*) AS cnt FROM {quoted_table} WHERE {quoted_col} IS NOT NULL GROUP BY {quoted_col} ORDER BY cnt DESC"
            )
        } else {
            format!(
                "SELECT {quoted_col}, COUNT(*) AS cnt FROM {quoted_table} WHERE {quoted_col} IS NOT NULL GROUP BY {quoted_col} ORDER BY cnt DESC LIMIT {top_k}"
            )
        };
        match query_all_rows(connection, &top_sql, timeout, deadline).await {
            Ok(rows) => {
                for row in rows {
                    if let (Some(val), Some(cnt)) = (
                        row.first()
                            .and_then(|v| value_to_option_string(v, max_cell_bytes)),
                        row.get(1).and_then(value_to_u64),
                    ) {
                        top_values.push(TopValue {
                            value: val,
                            count: cnt,
                        });
                    }
                }
            }
            Err(error) if is_aggregate_fallback_error(&error) => {}
            Err(error) => return Err(error),
        }
    }

    Ok(ColumnProfile {
        name: column_name.to_string(),
        data_type: data_type.to_string(),
        null_count,
        null_percent,
        distinct_count,
        min,
        max,
        top_values,
    })
}

async fn query_first_row(
    connection: &mut dyn Connection,
    sql: &str,
    active_timeout: Option<Duration>,
    deadline: Option<tokio::time::Instant>,
) -> Result<Option<Vec<Value>>> {
    crate::commands::command::run_query_with_deadline(
        connection,
        sql,
        active_timeout,
        deadline,
        "Profile",
        async |mut query_result| {
            Ok(query_result
                .next()
                .await?
                .map(Row::to_owned_values)
                .transpose()?)
        },
    )
    .await
}

async fn query_all_rows(
    connection: &mut dyn Connection,
    sql: &str,
    active_timeout: Option<Duration>,
    deadline: Option<tokio::time::Instant>,
) -> Result<Vec<Vec<Value>>> {
    crate::commands::command::run_query_with_deadline(
        connection,
        sql,
        active_timeout,
        deadline,
        "Profile",
        async |mut query_result| {
            let mut rows = Vec::new();
            while let Some(row) = query_result.next().await? {
                rows.push(row.to_owned_values()?);
            }
            Ok(rows)
        },
    )
    .await
}

async fn query_single_u64(
    connection: &mut dyn Connection,
    sql: &str,
    active_timeout: Option<Duration>,
    deadline: Option<tokio::time::Instant>,
) -> Result<Option<u64>> {
    let row = query_first_row(connection, sql, active_timeout, deadline).await?;
    Ok(row.and_then(|r| r.first().and_then(value_to_u64)))
}

fn value_to_u64(value: &Value) -> Option<u64> {
    match value {
        Value::I8(v) => u64::try_from(*v).ok(),
        Value::I16(v) => u64::try_from(*v).ok(),
        Value::I32(v) => u64::try_from(*v).ok(),
        Value::I64(v) => u64::try_from(*v).ok(),
        Value::I128(v) => u64::try_from(*v).ok(),
        Value::U8(v) => Some(u64::from(*v)),
        Value::U16(v) => Some(u64::from(*v)),
        Value::U32(v) => Some(u64::from(*v)),
        Value::U64(v) => Some(*v),
        Value::U128(v) => u64::try_from(*v).ok(),
        Value::String(s) => s.trim().parse().ok(),
        Value::Decimal(d) => d.to_string().parse().ok(),
        _ => None,
    }
}

fn value_to_option_string(value: &Value, max_cell_bytes: usize) -> Option<String> {
    if value.is_null() {
        None
    } else {
        let raw = value.to_string();
        Some(truncate_str(&raw, max_cell_bytes).into_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::{CommandManager, CommandOptions};
    use crate::writers::Output;
    use rsql_core::Configuration;
    use rsql_driver::Catalog;
    use rsql_drivers::{Column, MemoryQueryResult, Metadata, MockConnection, Schema, Table};
    use rsql_formatters::FormatterManager;
    use rustyline::history::DefaultHistory;

    #[tokio::test]
    async fn test_profile_missing_argument() {
        let mut config = Configuration::default();
        let options = CommandOptions {
            configuration: &mut config,
            command_manager: &CommandManager::default(),
            formatter_manager: &FormatterManager::default(),
            connection: &mut MockConnection::new(),
            history: &DefaultHistory::new(),
            input: vec![".profile".to_string()],
            output: &mut Output::default(),
        };
        assert!(matches!(
            Command.execute(options).await,
            Err(MissingArguments { .. })
        ));
    }

    #[tokio::test]
    async fn test_profile_json_and_table_output() -> Result<()> {
        let mut metadata = Metadata::default();
        let mut catalog = Catalog::new("main", true);
        let mut schema = Schema::new("public", true);
        let mut table = Table::new("orders");
        table.add_column(Column::new("status", "TEXT", false, None));
        schema.add(table);
        catalog.add(schema);
        metadata.add(catalog);

        let metadata_for_json = metadata.clone();
        let mut connection = MockConnection::new();
        connection
            .expect_metadata()
            .returning(move || Ok(metadata_for_json.clone()));
        connection.expect_query().returning(|sql, _| {
            if sql == r#"SELECT COUNT(*) FROM "orders""# {
                Ok(Box::pin(MemoryQueryResult::new(
                    vec!["cnt".to_string()],
                    vec![vec![Value::I64(10)]],
                )))
            } else if sql.starts_with(r#"SELECT COUNT("status"), COUNT(DISTINCT "status")"#) {
                Ok(Box::pin(MemoryQueryResult::new(
                    vec![
                        "c".to_string(),
                        "d".to_string(),
                        "mn".to_string(),
                        "mx".to_string(),
                    ],
                    vec![vec![
                        Value::I64(8),
                        Value::I64(2),
                        Value::String("closed".to_string()),
                        Value::String("open".to_string()),
                    ]],
                )))
            } else {
                Ok(Box::pin(MemoryQueryResult::new(
                    vec!["status".to_string(), "cnt".to_string()],
                    vec![
                        vec![Value::String("open".to_string()), Value::I64(5)],
                        vec![Value::String("closed".to_string()), Value::I64(3)],
                    ],
                )))
            }
        });

        let mut config = Configuration {
            color: false,
            results_format: "json".to_string(),
            ..Default::default()
        };
        let mut output = Output::default();
        Command
            .execute(CommandOptions {
                configuration: &mut config,
                command_manager: &CommandManager::default(),
                formatter_manager: &FormatterManager::default(),
                connection: &mut connection,
                history: &DefaultHistory::new(),
                input: vec![".profile".to_string(), "orders".to_string()],
                output: &mut output,
            })
            .await?;

        let parsed: serde_json::Value = serde_json::from_str(&output.to_string())?;
        assert_eq!(parsed["table"], "orders");
        assert_eq!(parsed["row_count"], 10);
        assert_eq!(parsed["columns"][0]["name"], "status");
        assert_eq!(parsed["columns"][0]["null_count"], 2);
        assert_eq!(parsed["columns"][0]["null_percent"], 20.0);
        assert_eq!(parsed["columns"][0]["distinct_count"], 2);
        assert_eq!(parsed["columns"][0]["min"], "closed");
        assert_eq!(parsed["columns"][0]["max"], "open");
        assert_eq!(parsed["columns"][0]["top_values"][0]["value"], "open");
        assert_eq!(parsed["columns"][0]["top_values"][0]["count"], 5);
        Ok(())
    }

    fn sample_profile_metadata() -> Metadata {
        let mut metadata = Metadata::default();
        let mut catalog = Catalog::new("main", true);
        let mut schema = Schema::new("public", true);
        let mut table = Table::new("items");
        table.add_column(Column::new("a", "TEXT", false, None));
        table.add_column(Column::new("b", "BLOB", false, None));
        schema.add(table);
        let mut view = rsql_drivers::View::new("items_v");
        view.add_column(Column::new("a", "TEXT", false, None));
        schema.add_view(view);
        catalog.add(schema);
        metadata.add(catalog);
        metadata
    }

    #[tokio::test]
    async fn test_profile_validation_errors() {
        assert_ne!(Command.args("en"), "");
        let metadata = sample_profile_metadata();
        let mut config = Configuration::default();

        assert!(
            Command
                .execute(CommandOptions {
                    configuration: &mut config,
                    command_manager: &CommandManager::default(),
                    formatter_manager: &FormatterManager::default(),
                    connection: &mut MockConnection::new(),
                    history: &DefaultHistory::new(),
                    input: vec![
                        ".profile".to_string(),
                        "items".to_string(),
                        "bad".to_string(),
                    ],
                    output: &mut Output::default(),
                })
                .await
                .is_err()
        );

        let mut empty_conn = MockConnection::new();
        empty_conn
            .expect_metadata()
            .returning(|| Ok(Metadata::default()));
        assert!(
            Command
                .execute(CommandOptions {
                    configuration: &mut config,
                    command_manager: &CommandManager::default(),
                    formatter_manager: &FormatterManager::default(),
                    connection: &mut empty_conn,
                    history: &DefaultHistory::new(),
                    input: vec![".profile".to_string(), "items".to_string()],
                    output: &mut Output::default(),
                })
                .await
                .is_err()
        );

        let mut conn_unknown = MockConnection::new();
        conn_unknown
            .expect_metadata()
            .returning(move || Ok(metadata.clone()));
        assert!(
            Command
                .execute(CommandOptions {
                    configuration: &mut config,
                    command_manager: &CommandManager::default(),
                    formatter_manager: &FormatterManager::default(),
                    connection: &mut conn_unknown,
                    history: &DefaultHistory::new(),
                    input: vec![".profile".to_string(), "missing".to_string()],
                    output: &mut Output::default(),
                })
                .await
                .is_err()
        );
    }

    #[cfg(all(feature = "format-psql", feature = "format-columnar"))]
    #[tokio::test]
    async fn test_profile_table_format_columnar_view_and_fallbacks() {
        let metadata = sample_profile_metadata();
        let md_psql = metadata.clone();
        let mut conn_psql = MockConnection::new();
        conn_psql
            .expect_metadata()
            .returning(move || Ok(md_psql.clone()));
        conn_psql.expect_query().returning(|sql, _| {
            if sql == r#"SELECT COUNT(*) FROM "items""# {
                Ok(Box::pin(MemoryQueryResult::new(
                    vec!["cnt".to_string()],
                    vec![vec![Value::I64(4)]],
                )))
            } else if sql.contains(r#"MIN("a")"#) {
                Err(rsql_drivers::Error::query("no min"))
            } else if sql == r#"SELECT COUNT("a"), COUNT(DISTINCT "a") FROM "items""# {
                Ok(Box::pin(MemoryQueryResult::new(
                    vec!["c".to_string(), "d".to_string()],
                    vec![vec![Value::U64(4), Value::U64(1)]],
                )))
            } else if sql.contains(r#"GROUP BY "a""#) {
                Ok(Box::pin(MemoryQueryResult::new(
                    vec!["a".to_string(), "cnt".to_string()],
                    vec![vec![Value::String("x".to_string()), Value::U64(4)]],
                )))
            } else if sql.contains(r#"COUNT("b")"#) && !sql.contains("DISTINCT") {
                Ok(Box::pin(MemoryQueryResult::new(
                    vec!["c".to_string()],
                    vec![vec![Value::I32(2)]],
                )))
            } else {
                Err(rsql_drivers::Error::query("unsupported"))
            }
        });

        let mut psql_cfg = Configuration {
            color: false,
            results_format: "psql".to_string(),
            query_timeout: Some(Duration::from_secs(5)),
            ..Default::default()
        };
        let mut out = Output::default();
        Command
            .execute(CommandOptions {
                configuration: &mut psql_cfg,
                command_manager: &CommandManager::default(),
                formatter_manager: &FormatterManager::default(),
                connection: &mut conn_psql,
                history: &DefaultHistory::new(),
                input: vec![".profile".to_string(), "items".to_string()],
                output: &mut out,
            })
            .await
            .unwrap();
        assert!(out.to_string().contains("x (4)"));

        let mut conn_view = MockConnection::new();
        conn_view
            .expect_metadata()
            .returning(move || Ok(metadata.clone()));
        conn_view.expect_query().returning(|_, _| {
            Ok(Box::pin(MemoryQueryResult::new(
                vec!["c".to_string()],
                vec![vec![Value::I64(0)]],
            )))
        });
        let mut col_cfg = Configuration {
            color: false,
            results_format: "columnar".to_string(),
            ..Default::default()
        };
        let mut col_out = Output::default();
        Command
            .execute(CommandOptions {
                configuration: &mut col_cfg,
                command_manager: &CommandManager::default(),
                formatter_manager: &FormatterManager::default(),
                connection: &mut conn_view,
                history: &DefaultHistory::new(),
                input: vec![".profile".to_string(), "items_v".to_string()],
                output: &mut col_out,
            })
            .await
            .unwrap();
        assert!(col_out.to_string().contains("\"row_count\":0"));
    }

    #[test]
    fn test_value_to_u64_and_option_string() {
        assert_eq!(value_to_u64(&Value::Decimal(42.into())), Some(42));
        assert_eq!(value_to_u64(&Value::Decimal((-1).into())), None);
        assert_eq!(value_to_u64(&Value::I8(1)), Some(1));
        assert_eq!(value_to_u64(&Value::I16(2)), Some(2));
        assert_eq!(value_to_u64(&Value::I32(3)), Some(3));
        assert_eq!(value_to_u64(&Value::I64(4)), Some(4));
        assert_eq!(value_to_u64(&Value::I128(5)), Some(5));
        assert_eq!(value_to_u64(&Value::U8(6)), Some(6));
        assert_eq!(value_to_u64(&Value::U16(7)), Some(7));
        assert_eq!(value_to_u64(&Value::U32(8)), Some(8));
        assert_eq!(value_to_u64(&Value::U64(9)), Some(9));
        assert_eq!(value_to_u64(&Value::U128(10)), Some(10));
        assert_eq!(value_to_u64(&Value::String(" 42 ".to_string())), Some(42));
        assert_eq!(value_to_u64(&Value::Bool(true)), None);
        assert_eq!(value_to_option_string(&Value::Null, 0), None);
        assert_eq!(
            value_to_option_string(&Value::String("a".to_string()), 0),
            Some("a".to_string())
        );
        let truncated = value_to_option_string(&Value::String("abcdefghij".to_string()), 5)
            .expect("truncated string");
        assert_eq!(truncated, "abcde... [truncated 5 bytes]");
    }

    #[tokio::test]
    async fn test_profile_mssql_top_clause_and_description() {
        assert_ne!(Command.description("en"), "");

        let mut conn = MockConnection::new();
        conn.expect_query().returning(|sql, _| {
            if sql.contains("MIN([col])") {
                Ok(Box::pin(MemoryQueryResult::new(
                    vec![],
                    vec![vec![
                        Value::U64(2),
                        Value::U64(1),
                        Value::String("a".to_string()),
                        Value::String("a".to_string()),
                    ]],
                )))
            } else {
                assert!(sql.contains("SELECT TOP 3"));
                Ok(Box::pin(MemoryQueryResult::new(
                    vec![],
                    vec![
                        vec![Value::String("a".to_string()), Value::U64(2)],
                        vec![Value::Null, Value::U64(1)],
                    ],
                )))
            }
        });
        let col = profile_column(
            &mut conn,
            DialectStyle::MsSql,
            "[t]",
            "col",
            "INT",
            2,
            3,
            0,
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(col.top_values.len(), 1);
    }

    #[tokio::test]
    async fn top_values_failure_keeps_aggregate_profile() {
        let mut conn = MockConnection::new();
        conn.expect_query().returning(|sql, _| {
            if sql.contains("GROUP BY") {
                return Err(rsql_drivers::Error::query("unsupported grouping"));
            }
            Ok(Box::pin(MemoryQueryResult::new(
                Vec::new(),
                vec![vec![Value::U64(1), Value::U64(1), Value::Null, Value::Null]],
            )))
        });
        let profile = profile_column(
            &mut conn,
            DialectStyle::MySql,
            "items",
            "item",
            "TEXT",
            3,
            2,
            0,
            None,
            None,
        )
        .await
        .unwrap();
        assert!(profile.top_values.is_empty());
        assert_eq!(profile.null_count, 2);
    }

    #[tokio::test]
    async fn test_profile_propagates_timeout_connection_and_basic_count_errors() {
        #[derive(Debug)]
        struct SlowProfileConnection {
            dirty: bool,
        }

        impl Connection for SlowProfileConnection {
            fn url(&self) -> &'static str {
                "slow://"
            }

            fn is_dirty(&self) -> bool {
                self.dirty
            }

            fn mark_dirty(&mut self) {
                self.dirty = true;
            }

            fn execute_refs<'c, 'p>(
                &'c mut self,
                _sql: &'p str,
                _params: &'p [rsql_drivers::ValueRef<'p>],
            ) -> rsql_drivers::BoxFuture<'p, rsql_drivers::Result<u64>>
            where
                'c: 'p,
            {
                Box::pin(std::future::pending())
            }

            fn query_refs<'c, 'p>(
                &'c mut self,
                _sql: &'p str,
                _params: &'p [rsql_drivers::ValueRef<'p>],
            ) -> rsql_drivers::BoxFuture<'p, rsql_drivers::Result<rsql_drivers::BoxQueryResult<'c>>>
            where
                'c: 'p,
            {
                Box::pin(std::future::pending())
            }
        }

        // Connection / IO errors must NOT fall back and must NOT fabricate 100% NULL stats.
        let mut conn_err = MockConnection::new();
        conn_err
            .expect_query()
            .returning(|_, _| Err(rsql_drivers::Error::connection("connection dropped")));
        let err = profile_column(
            &mut conn_err,
            DialectStyle::Standard,
            "\"t\"",
            "col",
            "INT",
            100,
            5,
            0,
            None,
            None,
        )
        .await
        .expect_err("connection error must propagate");
        assert!(err.to_string().contains("connection dropped"));

        // Even if aggregate queries return Query errors, failure on basic COUNT(col) must propagate.
        let mut basic_fail = MockConnection::new();
        basic_fail
            .expect_query()
            .returning(|_, _| Err(rsql_drivers::Error::query("table vanished")));
        let err = profile_column(
            &mut basic_fail,
            DialectStyle::Standard,
            "\"t\"",
            "col",
            "INT",
            100,
            5,
            0,
            None,
            None,
        )
        .await
        .expect_err("basic COUNT failure must propagate");
        assert!(err.to_string().contains("table vanished"));

        // Query timeout during column profiling must propagate immediately and mark connection dirty.
        let mut slow_conn = SlowProfileConnection { dirty: false };
        let timeout = Duration::from_millis(5);
        let err = profile_column(
            &mut slow_conn,
            DialectStyle::Standard,
            "\"t\"",
            "col",
            "INT",
            100,
            5,
            0,
            Some(timeout),
            Some(tokio::time::Instant::now() + timeout),
        )
        .await
        .expect_err("timeout must propagate");
        assert!(matches!(err, crate::commands::Error::QueryTimeout { .. }));
        assert!(slow_conn.is_dirty());
    }

    #[tokio::test]
    async fn test_profile_polars_schema_uses_unqualified_table_name() -> Result<()> {
        let mut metadata = Metadata::default();
        let mut catalog = Catalog::new("default", true);
        let mut schema = Schema::new("polars", true);
        let mut table = Table::new("users");
        table.add_column(Column::new("id", "INTEGER", false, None));
        schema.add(table);
        catalog.add(schema);
        metadata.add(catalog);

        let mut connection = MockConnection::new();
        connection
            .expect_metadata()
            .returning(move || Ok(metadata.clone()));
        connection.expect_query().returning(|sql, _| {
            assert!(
                !sql.contains(r#""polars"."#),
                "unexpected polars schema qualification in SQL: {sql}"
            );
            if sql == r#"SELECT COUNT(*) FROM "users""# {
                Ok(Box::pin(MemoryQueryResult::new(
                    vec!["cnt".to_string()],
                    vec![vec![Value::I64(2)]],
                )))
            } else if sql.starts_with(r#"SELECT COUNT("id"), COUNT(DISTINCT "id")"#) {
                Ok(Box::pin(MemoryQueryResult::new(
                    vec![
                        "c".to_string(),
                        "d".to_string(),
                        "mn".to_string(),
                        "mx".to_string(),
                    ],
                    vec![vec![
                        Value::I64(2),
                        Value::I64(2),
                        Value::I64(1),
                        Value::I64(2),
                    ]],
                )))
            } else {
                Ok(Box::pin(MemoryQueryResult::new(
                    vec!["id".to_string(), "cnt".to_string()],
                    vec![
                        vec![Value::I64(1), Value::I64(1)],
                        vec![Value::I64(2), Value::I64(1)],
                    ],
                )))
            }
        });

        let mut config = Configuration {
            color: false,
            results_format: "json".to_string(),
            ..Default::default()
        };
        let mut output = Output::default();
        let result = Command
            .execute(CommandOptions {
                configuration: &mut config,
                command_manager: &CommandManager::default(),
                formatter_manager: &FormatterManager::default(),
                connection: &mut connection,
                history: &DefaultHistory::new(),
                input: vec![".profile".to_string(), "users".to_string()],
                output: &mut output,
            })
            .await?;
        assert_eq!(result, LoopCondition::Continue);
        let parsed: serde_json::Value = serde_json::from_str(&output.to_string())?;
        assert_eq!(parsed["table"], "users");
        assert_eq!(parsed["row_count"], 2);
        Ok(())
    }
}
