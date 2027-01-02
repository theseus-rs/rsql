//! Exercise argument parsing, startup and process termination together.

use std::io::{self, Write};
use std::process::{Command, Output, Stdio};

fn isolated_cli(home: &std::path::Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rsql"));
    command
        .env_clear()
        .envs(std::env::vars_os().filter(|(name, _)| {
            !name
                .to_string_lossy()
                .to_ascii_uppercase()
                .starts_with("RSQL_")
        }));
    command
        .current_dir(home)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("AXOUPDATER_CONFIG_PATH", home)
        .env_remove("AXOUPDATER_CONFIG_WORKING_DIR")
        .env_remove("NO_COLOR")
        .env_remove("COLORFGBG")
        .env_remove("COLOR")
        .env_remove("DISABLE_UPDATE_CHECK")
        .env("RSQL_GLOBAL_LOCALE", "en")
        .env("FORCE_COLOR", "1")
        .env("TERM", "xterm")
        .env("RSQL_GLOBAL_ECHO", "false");
    command
}

fn run(args: &[&str], input: &[u8]) -> io::Result<Output> {
    let home = tempfile::tempdir()?;
    let mut child = isolated_cli(home.path())
        .args([
            "--agent",
            "no",
            "--disable-update-check",
            "--url",
            "rusqlite://",
        ])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("missing stdin pipe"))?
        .write_all(input)?;
    child.wait_with_output()
}

#[test]
fn test_repl_reads_multiple_commands_and_returns_exit_code() {
    let output = run(
        &[],
        b"SELECT 'first_value';\n.clear\nSELECT 'second_value';\n.exit 42\n",
    )
    .expect("run REPL");
    assert_eq!(output.status.code(), Some(42), "{output:?}");
    let stdout = String::from_utf8(output.stdout).expect("UTF-8 output");
    assert!(stdout.contains("first_value"));
    assert!(stdout.contains("second_value"));
}

#[test]
fn test_highlighted_query_formats() {
    for format in ["json", "jsonl", "columnar", "html", "xml", "yaml"] {
        let output = run(
            &[
                "--color",
                "always",
                "--format",
                format,
                "--",
                "SELECT 12345 AS quantity;",
            ],
            b"",
        )
        .expect("format query");
        assert!(output.status.success(), "{format}: {output:?}");
        let stdout = String::from_utf8(output.stdout).expect("UTF-8 output");
        assert!(stdout.contains("12345"), "{format}: {stdout}");
        assert!(stdout.contains("\x1b["), "{format}: {stdout}");
    }
}

#[test]
fn test_profile_not_found_exits_with_diagnostic() {
    let output = run(&["--profile", "missing"], b"").expect("run CLI");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(output.stdout, Vec::<u8>::new());
    assert!(String::from_utf8_lossy(&output.stderr).contains("Profile 'missing' not found"));
}

#[test]
fn test_bail_stops_repl_on_sql_error() {
    let output = run(&["--bail"], b"SELECT * FROM no_such_table;\n.exit 42\n").expect("run REPL");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
}

#[test]
fn test_empty_secret_stdin_is_rejected() {
    for args in [
        &[
            "profile",
            "add",
            "demo",
            "--url",
            "rusqlite://",
            "--secret-stdin",
        ][..],
        &["profile", "set-secret", "demo", "--secret-stdin"],
    ] {
        let output = run(args, b"\r\n").expect("run profile command");
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("Secret read from stdin was empty")
        );
    }
}

#[cfg(unix)]
#[test]
fn test_color_output_queries_terminal_background() {
    use expectrl::{Eof, Expect, Session};
    use std::time::Duration;

    let home = tempfile::tempdir().expect("temporary home");
    let mut command = isolated_cli(home.path());
    command
        .env("TERM", "xterm-256color")
        .env_remove("INSIDE_EMACS")
        .env_remove("TMUX")
        .args([
            "--agent",
            "no",
            "--color",
            "always",
            "--url",
            "rusqlite://",
            "--format",
            "json",
            "--",
            "SELECT 12345;",
        ]);
    let mut session = Session::spawn(command).expect("CLI in pseudo-terminal");
    session.set_expect_timeout(Some(Duration::from_secs(30)));
    let _ = session
        .expect("\x1b]11;?")
        .expect("OSC 11 background query");
    let _ = session.expect("12345").expect("query result after timeout");
    let _ = session.expect(Eof).expect("process exit");
}

#[test]
fn test_default_cli_configuration() {
    let home = tempfile::tempdir().expect("temporary home");
    let output = isolated_cli(home.path())
        .args([
            "--disable-update-check",
            "--url",
            "rusqlite://",
            "--",
            "SELECT 1;",
        ])
        .output()
        .expect("run CLI");
    assert!(output.status.success(), "{output:?}");
    assert!(home.path().join(".rsql/rsql.toml").is_file());
}
