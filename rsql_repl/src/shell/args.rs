use clap::Parser;
use clap_stdin::FileOrStdin;
use rsql_driver::redact_url;
use std::fmt;

#[cfg(feature = "driver-rusqlite")]
const DEFAULT_URL: &str = "rusqlite://";

#[cfg(not(feature = "driver-rusqlite"))]
const DEFAULT_URL: &str = "";

/// Command-line arguments controlling the REPL shell and query execution.
#[derive(Parser)]
pub struct ShellArgs {
    /// The output format (e.g., psql, ascii, csv, json, markdown).
    #[arg(long, env = "RSQL_RESULTS_FORMAT")]
    pub format: Option<String>,

    /// Display the column header (true|false).
    #[arg(long)]
    pub header: Option<bool>,

    /// Display the result footer (true|false).
    #[arg(long, env = "RSQL_RESULTS_FOOTER")]
    pub footer: Option<bool>,

    /// Display the query execution time (true|false).
    #[arg(long)]
    pub timer: Option<bool>,

    /// Display the number of rows returned (true|false).
    #[arg(long)]
    pub rows: Option<bool>,

    /// Display the number of rows changed (true|false).
    #[arg(long)]
    pub changes: Option<bool>,

    /// Limit the number of rows returned.
    #[arg(long)]
    pub limit: Option<usize>,

    /// Maximum byte length for individual cell values (`0` means no truncation).
    #[arg(long, env = "RSQL_RESULTS_MAX_CELL_BYTES")]
    pub max_cell_bytes: Option<usize>,

    /// Exit immediately with a non-zero status code when an error occurs.
    #[arg(
        long,
        num_args = 0..=1,
        default_missing_value = "true",
        env = "RSQL_GLOBAL_BAIL_ON_ERROR"
    )]
    pub bail: Option<bool>,

    /// Restrict SQL execution to read-only statements.
    #[arg(
        long,
        num_args = 0..=1,
        default_missing_value = "true",
        env = "RSQL_GLOBAL_READ_ONLY"
    )]
    pub read_only: Option<bool>,

    /// Disable REPL dot-commands so only SQL statements may be executed.
    #[arg(
        long,
        num_args = 0..=1,
        default_missing_value = "true",
        env = "RSQL_GLOBAL_SQL_ONLY"
    )]
    pub sql_only: Option<bool>,

    /// Per-statement execution timeout (e.g., `30s`, `500ms`, `2m`, or `0` to disable).
    #[arg(long, env = "RSQL_GLOBAL_TIMEOUT")]
    pub timeout: Option<String>,

    /// Named connection profile from configuration (`profiles.toml` / `rsql.toml`).
    #[arg(short = 'p', long, env = "RSQL_PROFILE")]
    pub profile: Option<String>,

    /// The URL of the data source (database, file, or remote resource).
    #[arg(short, long, default_value = DEFAULT_URL, env = "DATABASE_URL")]
    pub url: String,

    /// The input file to execute (use '-' for stdin).
    #[arg(short, long)]
    pub file: Option<FileOrStdin>,

    /// SQL queries or REPL commands to execute after '--'.
    #[arg(last = true)]
    pub commands: Vec<String>,
}

impl fmt::Debug for ShellArgs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ShellArgs")
            .field("format", &self.format)
            .field("header", &self.header)
            .field("footer", &self.footer)
            .field("timer", &self.timer)
            .field("rows", &self.rows)
            .field("changes", &self.changes)
            .field("limit", &self.limit)
            .field("max_cell_bytes", &self.max_cell_bytes)
            .field("bail", &self.bail)
            .field("read_only", &self.read_only)
            .field("sql_only", &self.sql_only)
            .field("timeout", &self.timeout)
            .field("profile", &self.profile)
            .field("url", &redact_url(&self.url))
            .field("file", &self.file)
            .field("commands", &self.commands)
            .finish()
    }
}

impl Default for ShellArgs {
    fn default() -> Self {
        Self {
            format: None,
            header: None,
            footer: None,
            timer: None,
            rows: None,
            changes: None,
            limit: None,
            max_cell_bytes: None,
            bail: None,
            read_only: None,
            sql_only: None,
            timeout: None,
            profile: None,
            url: DEFAULT_URL.to_string(),
            file: None,
            commands: vec![],
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn test_default() {
        let args = ShellArgs::default();
        assert_eq!(args.format, None);
        assert_eq!(args.header, None);
        assert_eq!(args.footer, None);
        assert_eq!(args.timer, None);
        assert_eq!(args.rows, None);
        assert_eq!(args.changes, None);
        assert_eq!(args.limit, None);
        assert_eq!(args.max_cell_bytes, None);
        assert_eq!(args.bail, None);
        assert_eq!(args.read_only, None);
        assert_eq!(args.sql_only, None);
        assert_eq!(args.timeout, None);
        assert_eq!(args.profile, None);
        assert_eq!(args.url, DEFAULT_URL);
        assert!(args.file.is_none());
        let empty_commands: Vec<String> = Vec::new();
        assert_eq!(args.commands, empty_commands);
    }
}
