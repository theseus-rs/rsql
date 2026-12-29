#![cfg(all(
    feature = "driver-rusqlite",
    feature = "format-json",
    feature = "format-psql"
))]
#![expect(
    clippy::panic_in_result_fn,
    reason = "test assertions intentionally panic when verification fails"
)]

use rsql_core::Configuration;
use rsql_repl::shell::{ShellArgs, ShellBuilder};
use rsql_repl::writers::Output;

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

fn run_commands(format: &str, commands: Vec<String>) -> Result<String> {
    let configuration = Configuration {
        color: false,
        bail_on_error: true,
        results_footer: false,
        results_format: format.to_string(),
        ..Default::default()
    };
    let output = Output::default();
    let mut shell = ShellBuilder::default()
        .with_configuration(configuration)
        .with_output(output)
        .build();
    let args = ShellArgs {
        url: "rusqlite://".to_string(),
        commands,
        ..Default::default()
    };

    let runtime = tokio::runtime::Runtime::new()?;
    let exit_code = runtime.block_on(shell.execute(&args))?;
    assert_eq!(exit_code, 0);
    Ok(shell.output.to_string())
}

#[test]
fn test_schema_json_and_ddl_with_rusqlite() -> Result<()> {
    let setup = vec![
        "CREATE TABLE users (id INTEGER PRIMARY KEY NOT NULL, email TEXT NOT NULL, status TEXT);"
            .to_string(),
        "CREATE TABLE orders (id INTEGER PRIMARY KEY NOT NULL, user_id INTEGER, amount INTEGER);"
            .to_string(),
    ];

    let mut json_cmds = setup.clone();
    json_cmds.push(".schema".to_string());
    let raw_json = run_commands("json", json_cmds)?;
    // Skip the two CREATE TABLE execute JSON lines and parse the trailing schema object
    let schema_start = raw_json.find("{\n").expect("pretty JSON schema object");
    let schema_json = raw_json.get(schema_start..).expect("valid UTF-8 slice");
    let parsed: serde_json::Value = serde_json::from_str(schema_json)?;
    let tables = parsed["tables"].as_array().expect("tables array");
    assert_eq!(tables.len(), 2);

    let mut ddl_cmds = setup;
    ddl_cmds.push(".schema".to_string());
    let ddl = run_commands("psql", ddl_cmds)?;
    assert!(ddl.contains(r#"CREATE TABLE "users""#));
    assert!(ddl.contains(r#"CREATE TABLE "orders""#));
    Ok(())
}

#[test]
fn test_sample_and_profile_with_rusqlite() -> Result<()> {
    let setup = vec![
        "CREATE TABLE items (id INTEGER PRIMARY KEY NOT NULL, category TEXT, price INTEGER);".to_string(),
        "INSERT INTO items VALUES (1, 'book', 10), (2, 'book', 20), (3, 'game', 50), (4, NULL, 30);".to_string(),
    ];

    let mut sample_cmds = setup.clone();
    sample_cmds.push(".sample items 2".to_string());
    let sample_out = run_commands("json", sample_cmds)?;
    let array_start = sample_out.find('[').expect("sample JSON array");
    let sample_json = sample_out.get(array_start..).expect("valid UTF-8 slice");
    let sampled: serde_json::Value = serde_json::from_str(sample_json)?;
    assert_eq!(sampled.as_array().map(Vec::len), Some(2));

    let mut profile_cmds = setup;
    profile_cmds.push(".profile items".to_string());
    let profile_out = run_commands("json", profile_cmds)?;
    let obj_start = profile_out.find("{\n").expect("profile JSON object");
    let profile_json = profile_out.get(obj_start..).expect("valid UTF-8 slice");
    let profiled: serde_json::Value = serde_json::from_str(profile_json)?;
    assert_eq!(profiled["table"], "items");
    assert_eq!(profiled["row_count"], 4);
    let cols = profiled["columns"].as_array().expect("columns array");
    let category = cols
        .iter()
        .find(|c| c["name"] == "category")
        .expect("category column");
    assert_eq!(category["null_count"], 1);
    assert_eq!(category["null_percent"], 25.0);
    assert_eq!(category["distinct_count"], 2);
    assert_eq!(category["top_values"][0]["value"], "book");
    assert_eq!(category["top_values"][0]["count"], 2);
    Ok(())
}
