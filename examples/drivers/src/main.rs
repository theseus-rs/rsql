#![expect(
    clippy::print_stdout,
    reason = "example binary prints query results to stdout"
)]

use rsql_drivers::{ConnectionExt, DriverManager, QueryResultExt, Result};

/// Example of using the `DriverManager` to connect to a database.
#[tokio::main]
async fn main() -> Result<()> {
    DriverManager::initialize()?;

    let database_url = "sqlite://";
    let mut connection = DriverManager::connect(database_url).await?;

    let _ = connection
        .execute(
            "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL)",
            &[],
        )
        .await?;

    let _ = connection
        .execute("INSERT INTO users (id, name) VALUES (1, 'John Doe')", &[])
        .await?;
    let _ = connection
        .execute("INSERT INTO users (id, name) VALUES (2, 'Jane Smith')", &[])
        .await?;

    let mut query_result = connection
        .query("SELECT id, name FROM users ORDER BY id", &[])
        .await?;

    let column_names = query_result
        .schema()
        .column_names()
        .collect::<Vec<_>>()
        .join(", ");
    println!("{column_names}");

    while let Some(row) = query_result.next().await? {
        let mut values = Vec::with_capacity(row.len());
        for index in 0..row.len() {
            values.push(row.get_ref(index)?.to_string());
        }
        let row_data = values.join(", ");
        println!("{row_data}");
    }
    drop(query_result);

    connection.close().await?;
    Ok(())
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn test_main() -> Result<()> {
        main()
    }
}
