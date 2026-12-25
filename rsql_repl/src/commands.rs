/// Toggle exiting after an error occurs.
pub mod bail;
/// List catalogs in the data source.
pub mod catalogs;
/// Toggle displaying the count of modified rows.
pub mod changes;
/// Clear the terminal screen.
pub mod clear;
/// Toggle ANSI color output.
pub mod color;
/// Core command traits, options, and [`CommandManager`].
pub mod command;
/// Toggle smart SQL completions.
pub mod completions;
/// Describe columns, indexes, and keys of a table or view.
pub mod describe;
/// Display available data drivers.
pub mod drivers;
/// Control echoing of executed commands and SQL statements.
pub mod echo;
/// Command error types and [`Result`] alias.
pub mod error;
/// Exit the REPL with an optional exit code.
pub mod exit;
/// Toggle displaying the result footer.
pub mod footer;
/// Display foreign key constraints for tables.
pub mod foreign;
/// Get or set the active result output format.
pub mod format;
/// Toggle displaying column headers.
pub mod header;
/// Display available REPL commands and descriptions.
pub mod help;
/// Show or toggle command history.
pub mod history;
/// Display indexes for tables.
pub mod indexes;
/// Get or set the maximum number of rows returned per query.
pub mod limit;
/// Get or set the display locale.
pub mod locale;
/// Redirect output to a file, the clipboard, or stdout.
pub mod output;
/// Display primary key constraints for tables.
pub mod primary;
/// Print a string to the current output.
pub mod print;
/// Profile column statistics and top values for a table or view.
pub mod profile;
/// Quit the REPL.
pub mod quit;
/// Read and execute SQL and commands from a file.
pub mod read;
/// Toggle displaying the returned row count.
pub mod rows;
/// Display sample rows from a table or view.
pub mod sample;
/// Export schema metadata as JSON or SQL DDL.
pub mod schema;
/// List schemas in the current catalog.
pub mod schemas;
/// Pause execution for a specified duration.
pub mod sleep;
/// Run an operating system command.
pub mod system;
/// List tables in the current schema.
pub mod tables;
/// Duplicate output to a file or the clipboard in addition to stdout.
pub mod tee;
/// Toggle displaying query execution times.
pub mod timer;
/// List views in the current schema.
pub mod views;

pub use command::{
    CommandManager, CommandOptions, LoopCondition, ShellCommand, ToggleShellCommand,
};
pub use error::{Error, Result};
