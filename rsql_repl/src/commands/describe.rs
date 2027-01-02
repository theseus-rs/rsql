use crate::commands::Error::{InvalidOption, MissingArguments};
use crate::commands::schema::is_json_format;
use crate::commands::{CommandOptions, LoopCondition, Result, ShellCommand};
use async_trait::async_trait;
use rsql_drivers::{MemoryQueryResult, Table, Value, View};
use rsql_formatters::{Highlighter, Results};
use rust_i18n::t;
use serde::Serialize;

#[derive(Serialize)]
struct DescribeColumn<'a> {
    name: &'a str,
    data_type: &'a str,
    not_null: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    default: Option<&'a str>,
}

#[derive(Serialize)]
struct DescribeIndex<'a> {
    name: &'a str,
    columns: &'a [String],
    unique: bool,
}

#[derive(Serialize)]
struct DescribePrimaryKey<'a> {
    name: &'a str,
    columns: &'a [String],
    inferred: bool,
}

#[derive(Serialize)]
struct DescribeForeignKey<'a> {
    name: &'a str,
    columns: &'a [String],
    referenced_table: &'a str,
    referenced_columns: &'a [String],
    inferred: bool,
}

#[derive(Serialize)]
struct DescribeExport<'a> {
    name: &'a str,
    kind: &'static str,
    columns: Vec<DescribeColumn<'a>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    indexes: Vec<DescribeIndex<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    primary_key: Option<DescribePrimaryKey<'a>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    foreign_keys: Vec<DescribeForeignKey<'a>>,
}

fn escape_xml(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            '\t' => out.push_str("&#x9;"),
            '\n' => out.push_str("&#xA;"),
            '\r' => out.push_str("&#xD;"),
            '\u{20}'..='\u{D7FF}' | '\u{E000}'..='\u{FFFD}' | '\u{10000}'..='\u{10FFFF}' => {
                out.push(ch);
            }
            _ => out.push('\u{FFFD}'),
        }
    }
    out
}

fn write_describe_xml(xml: &mut String, export: &DescribeExport<'_>) -> std::fmt::Result {
    use std::fmt::Write;
    writeln!(
        xml,
        "<describe name=\"{}\" kind=\"{}\">",
        escape_xml(export.name),
        export.kind
    )?;
    xml.push_str("  <columns>\n");
    for col in &export.columns {
        let default_attr = col
            .default
            .map_or_else(String::new, |d| format!(" default=\"{}\"", escape_xml(d)));
        writeln!(
            xml,
            "    <column name=\"{}\" type=\"{}\" not_null=\"{}\"{default_attr}/>",
            escape_xml(col.name),
            escape_xml(col.data_type),
            col.not_null,
        )?;
    }
    xml.push_str("  </columns>\n");
    if !export.indexes.is_empty() {
        xml.push_str("  <indexes>\n");
        for idx in &export.indexes {
            writeln!(
                xml,
                "    <index name=\"{}\" columns=\"{}\" unique=\"{}\"/>",
                escape_xml(idx.name),
                escape_xml(&idx.columns.join(", ")),
                idx.unique
            )?;
        }
        xml.push_str("  </indexes>\n");
    }
    if let Some(pk) = &export.primary_key {
        writeln!(
            xml,
            "  <primary_key name=\"{}\" columns=\"{}\" inferred=\"{}\"/>",
            escape_xml(pk.name),
            escape_xml(&pk.columns.join(", ")),
            pk.inferred
        )?;
    }
    if !export.foreign_keys.is_empty() {
        xml.push_str("  <foreign_keys>\n");
        for fk in &export.foreign_keys {
            writeln!(
                xml,
                "    <foreign_key name=\"{}\" columns=\"{}\" referenced_table=\"{}\" referenced_columns=\"{}\" inferred=\"{}\"/>",
                escape_xml(fk.name),
                escape_xml(&fk.columns.join(", ")),
                escape_xml(fk.referenced_table),
                escape_xml(&fk.referenced_columns.join(", ")),
                fk.inferred
            )?;
        }
        xml.push_str("  </foreign_keys>\n");
    }
    xml.push_str("</describe>");
    Ok(())
}

fn render_describe_xml(export: &DescribeExport<'_>) -> String {
    let mut xml = String::new();
    let _write_result = write_describe_xml(&mut xml, export);
    xml
}

/// Describe the specified database object.
#[derive(Debug, Default)]
pub struct Command;

#[async_trait]
impl ShellCommand for Command {
    fn name(&self, locale: &str) -> String {
        t!("describe_command", locale = locale).to_string()
    }

    fn args(&self, locale: &str) -> String {
        t!("describe_argument", locale = locale).to_string()
    }

    fn description(&self, locale: &str) -> String {
        t!("describe_description", locale = locale).to_string()
    }

    #[expect(
        clippy::too_many_lines,
        reason = "describing an object assembles several related metadata result sets"
    )]
    async fn execute<'a>(&self, options: CommandOptions<'a>) -> Result<LoopCondition> {
        let configuration = options.configuration;
        let output = options.output;
        let locale = &configuration.locale;

        if options.input.len() <= 1 {
            return Err(MissingArguments {
                command_name: self.name(locale),
                arguments: self.args(locale),
            });
        }

        let metadata = options.connection.metadata().await?;
        let object_name = options.input.get(1).map_or("", String::as_str);

        let column_label = t!("describe_column", locale = locale).to_string();
        let type_label = t!("describe_type", locale = locale).to_string();
        let nullable_label = t!("describe_not_null", locale = locale).to_string();
        let default_label = t!("describe_default", locale = locale).to_string();
        let table_column_labels = vec![column_label, type_label, nullable_label, default_label];
        let mut table_column_rows = Vec::new();

        let index_label = t!("index", locale = locale).to_string();
        let index_columns_label = t!("describe_columns", locale = locale).to_string();
        let index_unique_label = t!("describe_unique", locale = locale).to_string();
        let indexes_column_labels = vec![index_label, index_columns_label, index_unique_label];
        let mut indexes_column_rows = Vec::new();

        let pk_label = t!("describe_primary_key", locale = locale).to_string();
        let pk_columns_label = t!("describe_columns", locale = locale).to_string();
        let pk_inferred_label = t!("describe_inferred", locale = locale).to_string();
        let pk_column_labels = vec![pk_label, pk_columns_label, pk_inferred_label];
        let mut pk_rows = Vec::new();

        let fk_label = t!("describe_foreign_key", locale = locale).to_string();
        let fk_columns_label = t!("describe_columns", locale = locale).to_string();
        let fk_ref_table_label = t!("describe_referenced_table", locale = locale).to_string();
        let fk_ref_columns_label = t!("describe_referenced_columns", locale = locale).to_string();
        let fk_inferred_label = t!("describe_inferred", locale = locale).to_string();
        let fk_column_labels = vec![
            fk_label,
            fk_columns_label,
            fk_ref_table_label,
            fk_ref_columns_label,
            fk_inferred_label,
        ];
        let mut fk_rows = Vec::new();

        let mut table: Option<&Table> = None;
        let mut view: Option<&View> = None;

        if let Some(catalog) = metadata.current_catalog()
            && let Some(schema) = catalog.current_schema()
        {
            table = schema.get(object_name);
            if table.is_none() {
                view = schema.get_view(object_name);
            }
        }

        let is_view = view.is_some();

        // Collect columns from either a table or a view
        let columns_iter: Vec<&rsql_drivers::Column> = if let Some(table) = table {
            table.columns().collect()
        } else if let Some(view) = view {
            view.columns().collect()
        } else {
            return Err(InvalidOption {
                command_name: self.name(locale),
                option: object_name.to_string(),
            });
        };

        for column in columns_iter {
            let not_null = if column.not_null() {
                t!("yes", locale = locale).to_string()
            } else {
                t!("no", locale = locale).to_string()
            };
            let row = vec![
                Value::String(column.name().to_string()),
                Value::String(column.data_type().to_string()),
                Value::String(not_null),
                Value::String(column.default().unwrap_or("").to_string()),
            ];
            table_column_rows.push(row);
        }

        // Only collect indexes, primary keys, and foreign keys for tables (not views)
        if let Some(table) = table {
            let list_delimiter = t!("list_delimiter", locale = locale);
            for index in table.indexes() {
                let unique = if index.unique() {
                    t!("yes", locale = locale).to_string()
                } else {
                    t!("no", locale = locale).to_string()
                };
                let row = vec![
                    Value::String(index.name().to_string()),
                    Value::String(index.columns().join(&*list_delimiter)),
                    Value::String(unique),
                ];
                indexes_column_rows.push(row);
            }

            if let Some(pk) = table.primary_key() {
                let inferred = if pk.inferred() {
                    t!("yes", locale = locale).to_string()
                } else {
                    t!("no", locale = locale).to_string()
                };
                let row = vec![
                    Value::String(pk.name().to_string()),
                    Value::String(pk.columns().join(&*list_delimiter)),
                    Value::String(inferred),
                ];
                pk_rows.push(row);
            }

            for fk in table.foreign_keys() {
                let inferred = if fk.inferred() {
                    t!("yes", locale = locale).to_string()
                } else {
                    t!("no", locale = locale).to_string()
                };
                let row = vec![
                    Value::String(fk.name().to_string()),
                    Value::String(fk.columns().join(&*list_delimiter)),
                    Value::String(fk.referenced_table().to_string()),
                    Value::String(fk.referenced_columns().join(&*list_delimiter)),
                    Value::String(inferred),
                ];
                fk_rows.push(row);
            }
        }

        let formatter_options = &mut configuration.get_formatter_options();
        let result_format = &configuration.results_format;

        if is_json_format(result_format.as_str()) || result_format == "xml" {
            let export = DescribeExport {
                name: object_name,
                kind: if is_view { "view" } else { "table" },
                columns: if let Some(table) = table {
                    table
                        .columns()
                        .map(|c| DescribeColumn {
                            name: c.name(),
                            data_type: c.data_type(),
                            not_null: c.not_null(),
                            default: c.default(),
                        })
                        .collect()
                } else if let Some(view) = view {
                    view.columns()
                        .map(|c| DescribeColumn {
                            name: c.name(),
                            data_type: c.data_type(),
                            not_null: c.not_null(),
                            default: c.default(),
                        })
                        .collect()
                } else {
                    Vec::new()
                },
                indexes: table.map_or_else(Vec::new, |t| {
                    t.indexes()
                        .map(|i| DescribeIndex {
                            name: i.name(),
                            columns: i.columns(),
                            unique: i.unique(),
                        })
                        .collect()
                }),
                primary_key: table
                    .and_then(Table::primary_key)
                    .map(|pk| DescribePrimaryKey {
                        name: pk.name(),
                        columns: pk.columns(),
                        inferred: pk.inferred(),
                    }),
                foreign_keys: table.map_or_else(Vec::new, |t| {
                    t.foreign_keys()
                        .map(|fk| DescribeForeignKey {
                            name: fk.name(),
                            columns: fk.columns(),
                            referenced_table: fk.referenced_table(),
                            referenced_columns: fk.referenced_columns(),
                            inferred: fk.inferred(),
                        })
                        .collect()
                }),
            };

            if is_json_format(result_format.as_str()) {
                let json = if matches!(result_format.as_str(), "columnar" | "jsonl") {
                    serde_json::to_string(&export)?
                } else {
                    serde_json::to_string_pretty(&export)?
                };
                let highlighter = Highlighter::for_output(formatter_options, "json", output);
                writeln!(output, "{}", highlighter.highlight(&json)?)?;
            } else {
                let xml = render_describe_xml(&export);
                let highlighter = Highlighter::for_output(formatter_options, "xml", output);
                writeln!(output, "{}", highlighter.highlight(&xml)?)?;
            }
            return Ok(LoopCondition::Continue);
        }

        let query_result = MemoryQueryResult::new(table_column_labels, table_column_rows);
        let mut table_results = Results::Query(Box::pin(query_result));
        let formatter =
            crate::commands::command::get_formatter(options.formatter_manager, result_format)?;

        // Explicitly set the header to true and the footer to false and restore the values before
        // returning from the function
        let header = formatter_options.header;
        let footer = formatter_options.footer;
        formatter_options.header = true;
        formatter_options.footer = false;

        formatter
            .format(formatter_options, &mut table_results, output)
            .await?;

        if !is_view {
            if !indexes_column_rows.is_empty() {
                let query_result =
                    MemoryQueryResult::new(indexes_column_labels, indexes_column_rows);
                let mut indexes_results = Results::Query(Box::pin(query_result));
                writeln!(output)?;
                formatter
                    .format(formatter_options, &mut indexes_results, output)
                    .await?;
            }

            if !pk_rows.is_empty() {
                let query_result = MemoryQueryResult::new(pk_column_labels, pk_rows);
                let mut pk_results = Results::Query(Box::pin(query_result));
                writeln!(output)?;
                formatter
                    .format(formatter_options, &mut pk_results, output)
                    .await?;
            }

            if !fk_rows.is_empty() {
                let query_result = MemoryQueryResult::new(fk_column_labels, fk_rows);
                let mut fk_results = Results::Query(Box::pin(query_result));
                writeln!(output)?;
                formatter
                    .format(formatter_options, &mut fk_results, output)
                    .await?;
            }
        }

        formatter_options.header = header;
        formatter_options.footer = footer;
        Ok(LoopCondition::Continue)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::{CommandManager, CommandOptions};
    use crate::writers::Output;
    #[cfg(feature = "format-psql")]
    use indoc::indoc;
    use rsql_core::Configuration;
    use rsql_driver::Catalog;
    #[cfg(feature = "format-psql")]
    use rsql_drivers::{Column, ForeignKey, Index, PrimaryKey};
    use rsql_drivers::{Metadata, MockConnection, Schema};
    use rsql_formatters::FormatterManager;
    use rustyline::history::DefaultHistory;

    #[test]
    fn test_name() {
        let name = Command.name("en");
        assert_eq!(name, "describe");
    }

    #[test]
    fn test_args() {
        let args = Command.args("en");
        assert_eq!(args, "<table|view>");
    }

    #[test]
    fn test_description() {
        let description = Command.description("en");
        assert_eq!(description, "Describe a table or view in the schema");
    }

    #[tokio::test]
    async fn test_execute_no_args() -> Result<()> {
        let options = CommandOptions {
            configuration: &mut Configuration::default(),
            command_manager: &CommandManager::default(),
            formatter_manager: &FormatterManager::default(),
            connection: &mut MockConnection::new(),
            history: &DefaultHistory::new(),
            input: vec![".describe".to_string()],
            output: &mut Output::default(),
        };

        let result = Command.execute(options).await;
        assert!(result.is_err());

        Ok(())
    }

    #[tokio::test]
    async fn test_execute_invalid_table() -> Result<()> {
        let mut metadata = Metadata::default();
        let mut catalog = Catalog::new("default", true);
        let schema = Schema::default();
        catalog.add(schema);
        metadata.add(catalog);
        let mock_connection = &mut MockConnection::new();
        mock_connection
            .expect_metadata()
            .returning(move || Ok(metadata.clone()));

        let options = CommandOptions {
            configuration: &mut Configuration::default(),
            command_manager: &CommandManager::default(),
            formatter_manager: &FormatterManager::default(),
            connection: mock_connection,
            history: &DefaultHistory::new(),
            input: vec![".describe".to_string(), "foo".to_string()],
            output: &mut Output::default(),
        };

        let result = Command.execute(options).await;
        assert!(result.is_err());

        Ok(())
    }

    #[cfg(feature = "format-psql")]
    #[tokio::test]
    async fn test_execute() -> Result<()> {
        let configuration = &mut Configuration {
            color: false,
            results_format: "psql".to_string(),
            ..Default::default()
        };
        let mut metadata = Metadata::default();
        let mut catalog = Catalog::new("default", true);
        let mut schema = Schema::new("default", true);
        let table_name = "users";
        let mut table = Table::new(table_name);
        table.add_column(Column::new("id", "INTEGER", true, None));
        table.add_column(Column::new("name", "TEXT", false, None));
        table.add_index(Index::new("users_id_idx", vec!["id"], true));
        table.add_index(Index::new("users_name_idx", vec!["name"], false));
        table.set_primary_key(PrimaryKey::new("users_pkey", vec!["id"], false));
        table.add_foreign_key(ForeignKey::new(
            "fk_users_org",
            vec!["org_id"],
            "organizations",
            vec!["id"],
            false,
        ));
        schema.add(table);
        catalog.add(schema);
        metadata.add(catalog);

        let mock_connection = &mut MockConnection::new();
        mock_connection
            .expect_metadata()
            .returning(move || Ok(metadata.clone()));
        let mut output = Output::default();
        let options = CommandOptions {
            configuration,
            command_manager: &CommandManager::default(),
            formatter_manager: &FormatterManager::default(),
            connection: mock_connection,
            history: &DefaultHistory::new(),
            input: vec![".describe".to_string(), table_name.to_string()],
            output: &mut output,
        };

        let result = Command.execute(options).await?;

        assert_eq!(result, LoopCondition::Continue);
        let contents = output.to_string().replace("\r\n", "\n");
        let expected = indoc! {r"
              Column |  Type   | Not null | Default 
             --------+---------+----------+---------
              id     | INTEGER | Yes      |         
              name   | TEXT    | No       |         
             
                  Index      | Columns | Unique
             ----------------+---------+--------
              users_id_idx   | id      | Yes    
              users_name_idx | name    | No     
             
              Primary Key | Columns | Inferred
             -------------+---------+----------
              users_pkey  | id      | No       
             
              Foreign Key  | Columns | Referenced Table | Referenced Columns | Inferred
             --------------+---------+------------------+--------------------+----------
              fk_users_org | org_id  | organizations    | id                 | No       
        "};
        let normalize =
            |s: &str| -> String { s.lines().map(str::trim_end).collect::<Vec<_>>().join("\n") };
        assert_eq!(normalize(&contents), normalize(expected));

        Ok(())
    }

    #[cfg(feature = "format-psql")]
    #[tokio::test]
    async fn test_execute_view() -> Result<()> {
        let configuration = &mut Configuration {
            color: false,
            results_format: "psql".to_string(),
            ..Default::default()
        };
        let mut metadata = Metadata::default();
        let mut catalog = Catalog::new("default", true);
        let mut schema = Schema::new("default", true);
        let view_name = "active_users";
        let mut view = View::new(view_name);
        view.add_column(Column::new("id", "INTEGER", true, None));
        view.add_column(Column::new("name", "TEXT", false, None));
        schema.add_view(view);
        catalog.add(schema);
        metadata.add(catalog);

        let mock_connection = &mut MockConnection::new();
        mock_connection
            .expect_metadata()
            .returning(move || Ok(metadata.clone()));
        let mut output = Output::default();
        let options = CommandOptions {
            configuration,
            command_manager: &CommandManager::default(),
            formatter_manager: &FormatterManager::default(),
            connection: mock_connection,
            history: &DefaultHistory::new(),
            input: vec![".describe".to_string(), view_name.to_string()],
            output: &mut output,
        };

        let result = Command.execute(options).await?;

        assert_eq!(result, LoopCondition::Continue);
        let contents = output.to_string().replace("\r\n", "\n");
        let expected = indoc! {r"
              Column |  Type   | Not null | Default 
             --------+---------+----------+---------
              id     | INTEGER | Yes      |         
              name   | TEXT    | No       |         
        "};
        assert_eq!(contents, expected);

        Ok(())
    }
}
