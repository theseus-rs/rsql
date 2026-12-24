use clap::Parser;
use clap_stdin::FileOrStdin;

#[cfg(feature = "driver-rusqlite")]
const DEFAULT_URL: &str = "rusqlite://";

#[cfg(not(feature = "driver-rusqlite"))]
const DEFAULT_URL: &str = "";

/// Command-line arguments controlling the REPL shell and query execution.
#[derive(Debug, Parser)]
pub struct ShellArgs {
    /// The output format (e.g., psql, ascii, csv, json, markdown).
    #[arg(long)]
    pub format: Option<String>,

    /// Display the column header (true|false).
    #[arg(long)]
    pub header: Option<bool>,

    /// Display the result footer (true|false).
    #[arg(long)]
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
        assert_eq!(args.url, DEFAULT_URL);
        assert!(args.file.is_none());
        let empty_commands: Vec<String> = Vec::new();
        assert_eq!(args.commands, empty_commands);
    }
}
