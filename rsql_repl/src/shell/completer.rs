use std::matches;
use std::sync::{Arc, LazyLock, RwLock};

use rsql_core::Configuration;
use rsql_drivers::{Metadata, Table};
use rustyline::Context;
use rustyline::completion::{Candidate, Completer, Pair};
use sqlparser::keywords::Keyword;
use sqlparser::tokenizer::{Token, TokenWithSpan, Tokenizer};
use tracing::debug;

static CANDIDATES: LazyLock<Vec<Pair>> = LazyLock::new(init_candidates);

#[expect(
    clippy::too_many_lines,
    reason = "static catalog of SQL keyword completion candidates"
)]
fn init_candidates() -> Vec<Pair> {
    vec![
        Pair {
            display: "SELECT - Retrieve data from a table".to_string(),
            replacement: "SELECT".to_string(),
        },
        Pair {
            display: "FROM - Specify the source table".to_string(),
            replacement: "FROM".to_string(),
        },
        Pair {
            display: "WHERE - Filter the result set".to_string(),
            replacement: "WHERE".to_string(),
        },
        Pair {
            display: "ORDER BY - Sort the result set".to_string(),
            replacement: "ORDER BY".to_string(),
        },
        Pair {
            display: "GROUP BY - Group the result set".to_string(),
            replacement: "GROUP BY".to_string(),
        },
        Pair {
            display: "HAVING - Filter groups".to_string(),
            replacement: "HAVING".to_string(),
        },
        Pair {
            display: "LIMIT - Limit the result set".to_string(),
            replacement: "LIMIT".to_string(),
        },
        Pair {
            display: "OFFSET - Skip rows before starting".to_string(),
            replacement: "OFFSET".to_string(),
        },
        Pair {
            display: "UNION - Combine result sets".to_string(),
            replacement: "UNION".to_string(),
        },
        Pair {
            display: "INTERSECT - Return common rows".to_string(),
            replacement: "INTERSECT".to_string(),
        },
        Pair {
            display: "EXCEPT - Return rows that are not in the second result set".to_string(),
            replacement: "EXCEPT".to_string(),
        },
        Pair {
            display: "JOIN - Combine rows from two or more tables".to_string(),
            replacement: "JOIN".to_string(),
        },
        Pair {
            display: "INNER JOIN - Return rows when there is a match in both tables".to_string(),
            replacement: "INNER JOIN".to_string(),
        },
        Pair {
            display: "LEFT JOIN - Return all rows from the left table, and the matched rows from the right table".to_string(),
            replacement: "LEFT JOIN".to_string(),
        },
        Pair {
            display: "RIGHT JOIN - Return all rows from the right table, and the matched rows from the left table".to_string(),
            replacement: "RIGHT JOIN".to_string(),
        },
        Pair {
            display: "FULL JOIN - Return all rows when there is a match in one of the tables".to_string(),
            replacement: "FULL JOIN".to_string(),
        },
        Pair {
            display: "CROSS JOIN - Return the Cartesian product of the sets of rows from the joined tables".to_string(),
            replacement: "CROSS JOIN".to_string(),
        },
        Pair {
            display: "NATURAL JOIN - Return all rows from the joined tables that have a match in both tables".to_string(),
            replacement: "NATURAL JOIN".to_string(),
        },
        Pair {
            display: "ON - Specify the join condition".to_string(),
            replacement: "ON".to_string(),
        },
        Pair {
            display: "USING - Specify the columns for joining".to_string(),
            replacement: "USING".to_string(),
        },
        Pair {
            display: "SET - Modify data in a table".to_string(),
            replacement: "SET".to_string(),
        },
        Pair {
            display: "INSERT INTO - Insert new rows into a table".to_string(),
            replacement: "INSERT INTO".to_string(),
        },
        Pair {
            display: "INTO - Insert new rows into a table".to_string(),
            replacement: "INTO".to_string(),
        },
        Pair {
            display: "VALUES - Specify the values to insert".to_string(),
            replacement: "VALUES".to_string(),
        },
        Pair {
            display: "UPDATE - Modify existing rows in a table".to_string(),
            replacement: "UPDATE".to_string(),
        },
        Pair {
            display: "DELETE FROM - Delete rows from a table".to_string(),
            replacement: "DELETE FROM".to_string(),
        },
        Pair {
            display: "CREATE TABLE - Create a new table".to_string(),
            replacement: "CREATE TABLE".to_string(),
        },
        Pair {
            display: "ALTER TABLE - Modify a table".to_string(),
            replacement: "ALTER TABLE".to_string(),
        },
        Pair {
            display: "DROP TABLE - Delete a table".to_string(),
            replacement: "DROP TABLE".to_string(),
        },
        Pair {
            display: "CREATE INDEX - Create a new index".to_string(),
            replacement: "CREATE INDEX".to_string(),
        },
        Pair {
            display: "DROP INDEX - Delete an index".to_string(),
            replacement: "DROP INDEX".to_string(),
        },
        Pair {
            display: "CREATE VIEW - Create a new view".to_string(),
            replacement: "CREATE VIEW".to_string(),
        },
        Pair {
            display: "DROP VIEW - Delete a view".to_string(),
            replacement: "DROP VIEW".to_string(),
        },
        Pair {
            display: "CREATE SCHEMA - Create a new schema".to_string(),
            replacement: "CREATE SCHEMA".to_string(),
        },
        Pair {
            display: "DROP SCHEMA - Delete a schema".to_string(),
            replacement: "DROP SCHEMA".to_string(),
        },
        Pair {
            display: "GRANT - Give privileges to a user".to_string(),
            replacement: "GRANT".to_string(),
        },
        Pair {
            display: "REVOKE - Take privileges away from a user".to_string(),
            replacement: "REVOKE".to_string(),
        },
        Pair {
            display: "COMMIT - Save the changes".to_string(),
            replacement: "COMMIT".to_string(),
        },
        Pair {
            display: "ROLLBACK - Rollback the changes".to_string(),
            replacement: "ROLLBACK".to_string(),
        },
    ]
}

#[derive(Debug)]
enum Suggestion {
    Keyword(String),
    Schema,
    Table(String),
    TableInQuery(String),
    TableColumn(String),
}

impl Default for Suggestion {
    fn default() -> Self {
        Self::Keyword(String::new())
    }
}

#[derive(Debug)]
pub struct ReplCompleter {
    metadata: Arc<RwLock<Arc<Metadata>>>,
    smart_completions: bool,
}

impl ReplCompleter {
    pub fn with_config(configuration: &Configuration, metadata: Arc<Metadata>) -> Self {
        let mut completer = Self::new(metadata);
        completer.smart_completions = configuration.smart_completions;
        completer
    }

    pub fn new(metadata: Arc<Metadata>) -> Self {
        Self {
            metadata: Arc::new(RwLock::new(metadata)),
            smart_completions: true,
        }
    }

    pub(crate) fn metadata_handle(&self) -> Arc<RwLock<Arc<Metadata>>> {
        Arc::clone(&self.metadata)
    }

    pub(crate) fn set_metadata(&self, metadata: Arc<Metadata>) {
        let mut guard = self
            .metadata
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !Arc::ptr_eq(&guard, &metadata) {
            *guard = metadata;
        }
    }

    fn current_metadata(&self) -> Arc<Metadata> {
        let guard = self
            .metadata
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Arc::clone(&guard)
    }

    pub(crate) const fn set_smart_completions(&mut self, smart_completions: bool) {
        self.smart_completions = smart_completions;
    }

    /// identifies table names and aliases in `tokens`
    /// returns vector of tuples with `Table` and optional alias String.
    fn tables_in_query<'m>(
        metadata: &'m Metadata,
        tokens: &[TokenWithSpan],
    ) -> Vec<(&'m Table, Option<String>)> {
        let tokens_no_location: Vec<_> = tokens
            .iter()
            .filter_map(|token| {
                if matches!(token.token, Token::Whitespace(_)) {
                    None
                } else {
                    Some(&token.token)
                }
            })
            .collect();
        let table_aliases: Vec<_> = tokens_no_location
            .array_windows::<3>()
            .filter_map(|[first, second, third]| match (*first, *second, *third) {
                (Token::Word(table), Token::Word(as_keyword), Token::Word(alias))
                    if as_keyword.keyword == Keyword::AS =>
                {
                    Some((table.value.as_str(), alias.value.as_str()))
                }
                (Token::Word(table), Token::Word(alias), _)
                    if alias.keyword == Keyword::NoKeyword
                        && table.keyword == Keyword::NoKeyword =>
                {
                    Some((table.value.as_str(), alias.value.as_str()))
                }
                _ => None,
            })
            .collect();

        debug!("Table aliases found: {:?}", table_aliases);

        metadata
            .current_catalog_schema()
            .map_or_default(|schema| {
                tokens_no_location
                    .iter()
                    .filter_map(|token| {
                        if let Token::Word(word) = token {
                            schema.get(&word.value)
                        } else {
                            None
                        }
                    })
                    .collect::<Vec<&Table>>()
            })
            .into_iter()
            .map(|table| {
                (
                    table,
                    table_aliases
                        .iter()
                        .find(|(table_name, _)| table.name() == *table_name)
                        .map(|(_, alias)| (*alias).to_string()),
                )
            })
            .collect()
    }

    fn suggest_type(
        tokens: &[TokenWithSpan],
        token_at_cursor: &TokenWithSpan,
        tables: &[(&Table, Option<String>)],
    ) -> Suggestion {
        let token_string = token_at_cursor.token.to_string().trim().to_string();
        debug!("token at cursor: {token_at_cursor}");
        let Some(token_idx) = tokens
            .iter()
            .enumerate()
            .rfind(|(_, token)| token.span == token_at_cursor.span)
            .map(|(i, _)| i.saturating_sub(1))
        else {
            return Suggestion::default();
        };

        let Some((token_before_cursor_idx, token_before_cursor)) = tokens
            .iter()
            .enumerate()
            .rfind(|(i, token)| *i <= token_idx && !matches!(token.token, Token::Whitespace(_)))
        else {
            return Suggestion::Keyword(token_string);
        };

        Self::suggest_on_last_token(
            tokens,
            tables,
            token_at_cursor,
            token_before_cursor,
            token_before_cursor_idx,
        )
    }

    fn suggest_on_last_token(
        tokens: &[TokenWithSpan],
        tables: &[(&Table, Option<String>)],
        token_at_cursor: &TokenWithSpan,
        previous_token: &TokenWithSpan,
        previous_token_idx: usize,
    ) -> Suggestion {
        let token_string = token_at_cursor.token.to_string();
        debug!("token before cursor: {previous_token}");
        match &previous_token.token {
            Token::Comma | Token::Plus | Token::Eq | Token::Mul | Token::Div => {
                if let Some((previous_idx, previous_keyword)) =
                    find_previous_keyword(tokens, previous_token_idx)
                {
                    Self::suggest_on_last_token(
                        tokens,
                        tables,
                        token_at_cursor,
                        previous_keyword,
                        previous_idx,
                    )
                } else {
                    Suggestion::Keyword(token_string)
                }
            }
            Token::Word(word) => match word.keyword {
                Keyword::BY => {
                    if let Some((previous_idx, previous_keyword)) =
                        find_previous_keyword(tokens, previous_token_idx)
                    {
                        Self::suggest_on_last_token(
                            tokens,
                            tables,
                            token_at_cursor,
                            previous_keyword,
                            previous_idx,
                        )
                    } else {
                        Suggestion::Keyword(token_string)
                    }
                }
                Keyword::INSERT => Suggestion::Keyword("INTO".into()),
                Keyword::DELETE => Suggestion::Keyword("FROM".into()),
                Keyword::ON => Suggestion::TableInQuery(token_string.trim().to_string()),
                Keyword::FROM
                | Keyword::JOIN
                | Keyword::INTO
                | Keyword::UPDATE
                | Keyword::TABLE
                | Keyword::TRUNCATE => Suggestion::Table(token_string.trim().to_string()),
                Keyword::DATABASE | Keyword::USE => Suggestion::Schema,
                Keyword::NoKeyword
                | Keyword::SELECT
                | Keyword::WHERE
                | Keyword::ORDER
                | Keyword::GROUP => {
                    if let Some((table, _)) = tables.first().filter(|_| tables.len() == 1) {
                        Suggestion::TableColumn(table.name().to_string())
                    } else if let Some((table, _)) = tables.iter().find(|(t, a)| {
                        t.name() == word.value || a.as_ref().is_some_and(|a| a == &word.value)
                    }) {
                        Suggestion::TableColumn(table.name().to_string())
                    } else {
                        Suggestion::Keyword(token_string)
                    }
                }
                _ => Suggestion::Keyword(token_string),
            },
            _ => Suggestion::Keyword(token_string),
        }
    }

    fn matches_for_token(
        metadata: &Metadata,
        token_at_cursor: &TokenWithSpan,
        tables: &[(&Table, Option<String>)],
        suggestion: Suggestion,
    ) -> Vec<Pair> {
        debug!("Suggestion: {suggestion:?}");
        match suggestion {
            Suggestion::Keyword(starts_with) => CANDIDATES
                .iter()
                .filter(|c| c.replacement().starts_with(&starts_with))
                .cloned()
                .collect(),
            Suggestion::Table(starts_with) => {
                metadata.current_catalog_schema().map_or_default(|schema| {
                    schema
                        .tables()
                        .filter(|table| table.name().starts_with(starts_with.trim()))
                        .map(|table| Pair {
                            display: format!("Table: {}", table.name()),
                            replacement: table.name().to_string(),
                        })
                        .collect()
                })
            }
            Suggestion::TableColumn(table_name) => tables
                .iter()
                .find(|(table, _)| table.name() == table_name)
                .map_or_default(|(table, _)| {
                    let prefix = match &token_at_cursor.token {
                        Token::Period => String::new(),
                        token => token.to_string().trim().to_string(),
                    };
                    table
                        .columns()
                        .filter(|column| column.name().starts_with(&prefix))
                        .map(|column| Pair {
                            display: format!("Column: {}", column.name()),
                            replacement: column.name().to_string(),
                        })
                        .collect::<Vec<Pair>>()
                }),
            Suggestion::TableInQuery(prefix) => tables
                .iter()
                .flat_map(|(table, alias)| {
                    if let Some(alias) = alias {
                        vec![alias.clone(), table.name().to_string()]
                    } else {
                        vec![table.name().to_string()]
                    }
                })
                .filter(|table_alias| table_alias.starts_with(&prefix))
                .map(|table_alias| Pair {
                    display: format!("Table: {table_alias}"),
                    replacement: table_alias,
                })
                .collect(),
            Suggestion::Schema => metadata.current_catalog().map_or_default(|catalog| {
                catalog
                    .schemas()
                    .map(|schema| Pair {
                        display: format!("Schema: {}", schema.name()),
                        replacement: schema.name().to_string(),
                    })
                    .collect()
            }),
        }
    }

    fn get_completions(
        metadata: &Metadata,
        token_at_cursor: &TokenWithSpan,
        tokens: &[TokenWithSpan],
    ) -> Vec<Pair> {
        let tables = Self::tables_in_query(metadata, tokens);
        let suggestion = Self::suggest_type(tokens, token_at_cursor, &tables);
        Self::matches_for_token(metadata, token_at_cursor, &tables, suggestion)
    }
}

fn byte_offset_to_location(input: &str, byte_pos: usize) -> (u64, u64) {
    let clamped = byte_pos.min(input.len());
    let mut line_num = 1u64;
    let mut col_num = 1u64;
    for (idx, ch) in input.char_indices() {
        if idx >= clamped {
            break;
        }
        if ch == '\n' {
            line_num += 1;
            col_num = 1;
        } else {
            col_num += 1;
        }
    }
    (line_num, col_num)
}

fn location_to_byte_offset(input: &str, target_line: u64, target_col: u64) -> usize {
    let mut line_num = 1u64;
    let mut col_num = 1u64;
    for (idx, ch) in input.char_indices() {
        if line_num == target_line && col_num == target_col {
            return idx;
        }
        if ch == '\n' {
            if line_num == target_line {
                return idx;
            }
            line_num += 1;
            col_num = 1;
        } else {
            col_num += 1;
        }
    }
    input.len()
}

impl Completer for ReplCompleter {
    type Candidate = Pair;

    fn complete(
        &self,
        line: &str,
        pos: usize,
        _ctx: &Context,
    ) -> Result<(usize, Vec<Self::Candidate>), rustyline::error::ReadlineError> {
        let mut clamped_pos = pos.min(line.len());
        while clamped_pos > 0 && !line.is_char_boundary(clamped_pos) {
            clamped_pos -= 1;
        }

        if !self.smart_completions {
            let line_before_cursor = line.get(..clamped_pos).unwrap_or(line);
            let start = line_before_cursor
                .char_indices()
                .rfind(|&(_, c)| c.is_whitespace())
                .map_or(0, |(p, ch)| p + ch.len_utf8());
            let word = line.get(start..clamped_pos).unwrap_or_default();
            let candidates = CANDIDATES
                .iter()
                .filter(|c| c.replacement().starts_with(word))
                .cloned()
                .collect();
            return Ok((start, candidates));
        }

        let (cursor_line, cursor_col) = byte_offset_to_location(line, clamped_pos);
        debug!("looking for completions line: {line}, pos: ({cursor_line}, {cursor_col})");
        let metadata = self.current_metadata();
        let dialect = metadata.dialect();
        let Ok(tokens) = Tokenizer::new(dialect.as_ref(), line).tokenize_with_location() else {
            return Ok((clamped_pos, Vec::new()));
        };

        let Some(token_at_cursor) = tokens
            .iter()
            .rfind(|token| {
                (token.span.start.line, token.span.start.column) < (cursor_line, cursor_col)
            })
            .cloned()
        else {
            return Ok((clamped_pos, CANDIDATES.clone()));
        };

        let token_end = location_to_byte_offset(
            line,
            token_at_cursor.span.end.line,
            token_at_cursor.span.end.column,
        );
        match &token_at_cursor.token {
            Token::Whitespace(sqlparser::tokenizer::Whitespace::MultiLineComment(_))
                if clamped_pos < token_end =>
            {
                return Ok((clamped_pos, Vec::new()));
            }
            Token::Whitespace(sqlparser::tokenizer::Whitespace::SingleLineComment {
                comment,
                ..
            }) if clamped_pos < token_end
                || (!comment.ends_with('\n') && clamped_pos <= token_end) =>
            {
                return Ok((clamped_pos, Vec::new()));
            }
            _ => {}
        }

        let mut start = match token_at_cursor.token {
            Token::Period | Token::Whitespace(_) => token_end,
            _ => location_to_byte_offset(
                line,
                token_at_cursor.span.start.line,
                token_at_cursor.span.start.column,
            ),
        }
        .min(clamped_pos);
        while start > 0 && !line.is_char_boundary(start) {
            start -= 1;
        }
        let candidates = Self::get_completions(&metadata, &token_at_cursor, &tokens);

        Ok((start, candidates))
    }
}

fn find_previous_keyword(
    tokens: &[TokenWithSpan],
    index: usize,
) -> Option<(usize, &TokenWithSpan)> {
    tokens.iter().enumerate().rfind(|(i, token)| {
        *i < index
            && match &token.token {
                Token::Word(word) => !matches!(word.keyword, Keyword::NoKeyword | Keyword::ID),
                _ => false,
            }
    })
}

#[cfg(test)]
mod test {
    use rsql_driver::Catalog;
    use rsql_drivers::{Column, Schema};
    use rustyline::history::DefaultHistory;
    use sqlparser::dialect::GenericDialect;
    use sqlparser::tokenizer::Word;

    use super::*;
    use crate::shell::helper::ReplHelper;

    #[test]
    fn test_complete() -> crate::shell::Result<()> {
        let configuration = Configuration::default();
        let helper = ReplHelper::new(&configuration);
        let history = DefaultHistory::new();
        let context = Context::new(&history);
        let (start, candidates) = helper.complete("SEL", 3, &context)?;
        assert_eq!(start, 0);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].replacement(), "SELECT");
        Ok(())
    }

    #[test]
    fn test_keyword_completion() {
        let metadata = create_mock_metadata();
        let completer = ReplCompleter::new(metadata);
        let (start, candidates) = completer
            .complete("SEL", 3, &Context::new(&DefaultHistory::new()))
            .expect("valid completion");

        assert_eq!(start, 0);
        assert!(candidates.iter().any(|c| c.replacement() == "SELECT"));
    }

    #[test]
    fn test_completion_inside_sql_comments_never_exceeds_cursor() {
        let metadata = create_mock_metadata();
        let completer = ReplCompleter::new(metadata);
        let history = DefaultHistory::new();
        let ctx = Context::new(&history);

        for (line, pos) in [
            ("INSERT /* note */", 12),
            ("DELETE -- note", 10),
            ("DELETE -- note", 14),
            ("USE /* note */", 10),
            ("INSERT \r\n", 8),
        ] {
            let (start, candidates) = completer.complete(line, pos, &ctx).expect("valid");
            assert!(
                start <= pos,
                "start ({start}) must be <= pos ({pos}) for {line:?}"
            );
            assert!(line.is_char_boundary(start));
            if line.contains("/*") || line.contains("--") {
                assert!(
                    candidates.is_empty(),
                    "expected no completions inside comment for {line:?} at {pos}"
                );
            }
        }
    }

    #[test]
    fn test_basic_completion_past_end_of_line() {
        let metadata = create_mock_metadata();
        let mut completer = ReplCompleter::new(metadata);
        completer.smart_completions = false;
        let history = DefaultHistory::new();
        let ctx = Context::new(&history);
        let (start, candidates) = completer
            .complete("SEL", 10, &ctx)
            .expect("completion should tolerate a cursor past the end of the line");

        assert_eq!(start, 0);
        assert!(candidates.iter().any(|c| c.replacement() == "SELECT"));

        // Non-char-boundary pos must clamp cleanly and never return start > pos
        let (start_utf8, _) = completer
            .complete("é foo", 1, &ctx)
            .expect("completion should tolerate non-char-boundary cursor");
        assert!(start_utf8 <= 1);

        // Smart completion inside unterminated string literal must not wipe the line
        completer.smart_completions = true;
        let (start_unterm, unterm_candidates) = completer
            .complete("SELECT 'hello", 13, &ctx)
            .expect("completion should tolerate unterminated string literal");
        assert_eq!(start_unterm, 13);
        assert!(unterm_candidates.is_empty());
    }

    #[test]
    fn test_table_completion() {
        let metadata = create_mock_metadata();
        let completer = ReplCompleter::new(metadata);
        let (start, candidates) = completer
            .complete("SELECT * FROM u", 15, &Context::new(&DefaultHistory::new()))
            .expect("valid completion");

        assert_eq!(start, 14);
        assert!(candidates.iter().any(|c| c.replacement() == "users"));
    }

    #[test]
    fn test_column_completion() {
        let metadata = create_mock_metadata();
        let completer = ReplCompleter::new(metadata);
        let (start, candidates) = completer
            .complete(
                "SELECT id, n FROM users",
                12,
                &Context::new(&DefaultHistory::new()),
            )
            .expect("valid complete request failed");

        assert_eq!(start, 11);
        assert!(candidates.iter().any(|c| c.replacement() == "name"));
    }

    #[test]
    fn test_table_column_completion() {
        let metadata = create_mock_metadata();
        let completer = ReplCompleter::new(metadata);
        let (start, candidates) = completer
            .complete("SELECT users.", 13, &Context::new(&DefaultHistory::new()))
            .expect("valid completion");

        assert_eq!(start, 13);
        assert!(candidates.iter().any(|c| c.replacement() == "id"));
        assert!(candidates.iter().any(|c| c.replacement() == "name"));
        assert!(candidates.iter().any(|c| c.replacement() == "email"));
    }

    #[test]
    fn test_completion_with_alias() {
        let metadata = create_mock_metadata();
        let completer = ReplCompleter::new(metadata);
        let (start, candidates) = completer
            .complete(
                "SELECT u. FROM users u",
                9,
                &Context::new(&DefaultHistory::new()),
            )
            .expect("complete should not fail in this ");

        assert_eq!(start, 9);
        assert!(candidates.iter().any(|c| c.replacement() == "id"));
        assert!(candidates.iter().any(|c| c.replacement() == "name"));
        assert!(candidates.iter().any(|c| c.replacement() == "email"));
    }

    #[test]
    fn test_schema_completion() {
        let metadata = create_mock_metadata();
        let completer = ReplCompleter::new(metadata);
        let (start, candidates) = completer
            .complete("USE ", 4, &Context::new(&DefaultHistory::new()))
            .expect("valid completion call");

        assert_eq!(start, 4);
        assert!(candidates.iter().any(|c| c.replacement() == "public"));
    }

    #[test]
    fn test_completion_after_where() {
        let metadata = create_mock_metadata();
        let completer = ReplCompleter::new(metadata);
        let (start, candidates) = completer
            .complete(
                "SELECT * FROM users WHERE ",
                26,
                &Context::new(&DefaultHistory::new()),
            )
            .expect("valid completion call");

        assert_eq!(start, 26);
        assert!(candidates.iter().any(|c| c.replacement() == "id"));
        assert!(candidates.iter().any(|c| c.replacement() == "name"));
        assert!(candidates.iter().any(|c| c.replacement() == "email"));
    }

    #[test]
    fn test_completion_after_join() {
        let metadata = create_mock_metadata();
        let completer = ReplCompleter::new(metadata);
        let (start, candidates) = completer
            .complete(
                "SELECT * FROM users JOIN ",
                25,
                &Context::new(&DefaultHistory::new()),
            )
            .expect("valid completion call");

        assert_eq!(start, 25);
        assert!(candidates.iter().any(|c| c.replacement() == "orders"));
    }

    #[test]
    fn test_completion_after_on() {
        let metadata = create_mock_metadata();
        let completer = ReplCompleter::new(metadata);
        let (start, candidates) = completer
            .complete(
                "SELECT * FROM users JOIN orders ON ",
                35,
                &Context::new(&DefaultHistory::new()),
            )
            .expect("valid completion call");

        assert_eq!(start, 35);
        assert!(candidates.iter().any(|c| c.replacement() == "users"));
        assert!(candidates.iter().any(|c| c.replacement() == "orders"));
    }

    #[test]
    fn test_completion_after_on_with_aliases() {
        let metadata = create_mock_metadata();
        let completer = ReplCompleter::new(metadata);
        let (start, candidates) = completer
            .complete(
                "SELECT * FROM users u JOIN orders o ON ",
                39,
                &Context::new(&DefaultHistory::new()),
            )
            .expect("valid completion call");

        assert_eq!(start, 39);
        assert!(candidates.iter().any(|c| c.replacement() == "u"));
        assert!(candidates.iter().any(|c| c.replacement() == "o"));
        assert!(candidates.iter().any(|c| c.replacement() == "users"));
        assert!(candidates.iter().any(|c| c.replacement() == "orders"));

        let (start, candidates) = completer
            .complete(
                "SELECT * FROM users AS u JOIN orders AS o ON ",
                45,
                &Context::new(&DefaultHistory::new()),
            )
            .expect("valid completion call");
        assert_eq!(start, 45);
        assert!(candidates.iter().any(|c| c.replacement() == "u"));
        assert!(candidates.iter().any(|c| c.replacement() == "o"));
        assert!(candidates.iter().any(|c| c.replacement() == "users"));
        assert!(candidates.iter().any(|c| c.replacement() == "orders"));
    }

    #[test]
    fn test_completion_after_group_by() {
        let metadata = create_mock_metadata();
        let completer = ReplCompleter::new(metadata);
        let (start, candidates) = completer
            .complete(
                "SELECT COUNT(*) FROM users GROUP BY ",
                36,
                &Context::new(&DefaultHistory::new()),
            )
            .expect("valid completion call");

        assert_eq!(start, 36);
        assert!(candidates.iter().any(|c| c.replacement() == "id"));
        assert!(candidates.iter().any(|c| c.replacement() == "name"));
        assert!(candidates.iter().any(|c| c.replacement() == "email"));
    }

    #[test]
    fn test_completion_after_order_by() {
        let metadata = create_mock_metadata();
        let completer = ReplCompleter::new(metadata);
        let (start, candidates) = completer
            .complete(
                "SELECT * FROM users ORDER BY ",
                29,
                &Context::new(&DefaultHistory::new()),
            )
            .expect("valid completion call");

        assert_eq!(start, 29);
        assert!(candidates.iter().any(|c| c.replacement() == "id"));
        assert!(candidates.iter().any(|c| c.replacement() == "name"));
        assert!(candidates.iter().any(|c| c.replacement() == "email"));
    }

    #[test]
    fn test_completion_after_from() {
        let metadata = create_mock_metadata();
        let completer = ReplCompleter::new(metadata);
        let (start, candidates) = completer
            .complete("SELECT * FROM ", 14, &Context::new(&DefaultHistory::new()))
            .expect("valid completion call");

        assert_eq!(start, 14);
        assert!(candidates.iter().any(|c| c.replacement() == "users"));
        assert!(candidates.iter().any(|c| c.replacement() == "orders"));
    }

    fn create_mock_metadata() -> Arc<Metadata> {
        let mut schema = Schema::new("public", true);
        let mut users_table = Table::new("users");
        users_table.add_column(Column::new("id", "INT", false, None));
        users_table.add_column(Column::new("name", "VARCHAR", true, Some("")));
        users_table.add_column(Column::new("email", "VARCHAR", true, Some("")));

        let mut orders_table = Table::new("orders");
        orders_table.add_column(Column::new("id", "INT", false, None));
        orders_table.add_column(Column::new("user_id", "INT", true, None));
        orders_table.add_column(Column::new("total", "FLOAT", true, None));
        schema.add(users_table);
        schema.add(orders_table);

        let mut metadata = Metadata::new();
        let mut catalog = Catalog::new("default", true);
        catalog.add(schema);
        metadata.add(catalog);
        Arc::new(metadata)
    }

    #[test]
    fn test_find_previous_keyword() {
        let sql = "SELECT * FROM orders o JOIN users u ON o.user_id = u.id WHERE u.id = 7 AND o.total > 10.0";
        let tokens = Tokenizer::new(&GenericDialect, sql)
            .tokenize_with_location()
            .expect("valid sql");
        let mut index = tokens.len() - 1;

        let mut keywords_found: Vec<&TokenWithSpan> = vec![];
        while let Some((new_index, last_token)) = find_previous_keyword(&tokens, index) {
            index = new_index;
            keywords_found.push(last_token);
        }
        let expected = [
            Keyword::AND,
            Keyword::WHERE,
            Keyword::ON,
            Keyword::JOIN,
            Keyword::FROM,
            Keyword::SELECT,
        ];
        assert_eq!(keywords_found.len(), expected.len());

        keywords_found
            .iter()
            .zip(expected.iter())
            .for_each(|(found, expectation)| {
                assert!(matches!(found.token, Token::Word(Word { keyword, .. }) if keyword == *expectation));
            });
    }

    #[test]
    fn test_suggestion_default() {
        assert!(matches!(Suggestion::default(), Suggestion::Keyword(s) if s == String::new()));
    }

    #[test]
    fn test_additional_completion_branches() {
        let completer = ReplCompleter::new(create_mock_metadata());
        let history = DefaultHistory::new();
        let ctx = Context::new(&history);

        // Empty line returns all candidates
        let (start, candidates) = completer.complete("", 0, &ctx).unwrap();
        assert_eq!(start, 0);
        assert_eq!(candidates.len(), CANDIDATES.len());

        // INSERT -> INTO, DELETE -> FROM
        let (_, ins) = completer.complete("INSERT ", 7, &ctx).unwrap();
        assert!(ins.iter().any(|c| c.replacement() == "INTO"));
        let (_, del) = completer.complete("DELETE ", 7, &ctx).unwrap();
        assert!(del.iter().any(|c| c.replacement() == "FROM"));

        // AS alias and multi-table fallback when neither table matches
        let (_, as_alias) = completer
            .complete("SELECT u. FROM users AS u", 9, &ctx)
            .unwrap();
        assert!(as_alias.iter().any(|c| c.replacement() == "id"));

        // Comma and BY without previous keyword, and other keyword/symbol fallback
        let _ = completer.complete(", ", 2, &ctx).unwrap();
        let _ = completer.complete("BY ", 3, &ctx).unwrap();
        let _ = completer.complete("AND ", 4, &ctx).unwrap();
        let _ = completer.complete("; ", 2, &ctx).unwrap();
        let _ = completer
            .complete("SELECT unknown FROM users JOIN orders", 14, &ctx)
            .unwrap();
    }

    #[test]
    fn test_suggestions_at_start_and_after_join_alias() {
        let tokens = Tokenizer::new(&GenericDialect, "  sel")
            .tokenize_with_location()
            .expect("partial keyword");
        let cursor = tokens.last().expect("keyword");
        assert!(matches!(
            ReplCompleter::suggest_type(&[], cursor, &[]),
            Suggestion::Keyword(text) if text.is_empty()
        ));
        assert!(matches!(
            ReplCompleter::suggest_type(&tokens, cursor, &[]),
            Suggestion::Keyword(text) if text == "sel"
        ));

        let users = Table::new("users");
        let orders = Table::new("orders");
        let tables = [(&users, Some("u".into())), (&orders, Some("o".into()))];
        let tokens = Tokenizer::new(&GenericDialect, "SELECT u ")
            .tokenize_with_location()
            .expect("aliased query");
        assert!(matches!(
            ReplCompleter::suggest_type(&tokens, tokens.last().expect("cursor"), &tables),
            Suggestion::TableColumn(table) if table == "users"
        ));
    }

    #[test]
    fn test_metadata_handle_and_set_metadata() {
        let initial = Arc::new(Metadata::default());
        let completer = ReplCompleter::new(Arc::clone(&initial));
        let handle = completer.metadata_handle();
        assert!(Arc::ptr_eq(&handle.read().unwrap(), &initial));

        // Same Arc is a no-op
        completer.set_metadata(Arc::clone(&initial));
        assert!(Arc::ptr_eq(&handle.read().unwrap(), &initial));

        // Replacing metadata updates shared handle and completions
        let updated = create_mock_metadata();
        completer.set_metadata(Arc::clone(&updated));
        assert!(Arc::ptr_eq(&handle.read().unwrap(), &updated));
        let history = DefaultHistory::new();
        let ctx = Context::new(&history);
        let (_, candidates) = completer.complete("SELECT * FROM ", 14, &ctx).unwrap();
        assert!(candidates.iter().any(|c| c.replacement() == "users"));
    }
}
