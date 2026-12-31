use file_type::FileType;
#[cfg(target_family = "wasm")]
use rsql_driver::sniff_file_type;
#[cfg(not(target_family = "wasm"))]
use rsql_driver::sniff_file_type_async;
use rsql_driver::{
    BoxFuture, Connection, DriverManager, Error, Result, UrlExtension, file_path_to_url,
};
use url::Url;

#[derive(Debug)]
pub struct Driver;

impl rsql_driver::Driver for Driver {
    fn identifier(&self) -> &'static str {
        "file"
    }

    fn connect<'a>(&'a self, url: &'a str) -> BoxFuture<'a, Result<Box<dyn Connection>>> {
        Box::pin(async move {
            let parsed_url = Url::parse(url)?;
            let file_path = parsed_url.to_file()?;
            #[cfg(not(target_family = "wasm"))]
            let file_type = sniff_file_type_async(file_path.clone()).await?;
            #[cfg(target_family = "wasm")]
            let file_type = sniff_file_type(&file_path)?;
            let driver = DriverManager::get_by_file_type(file_type)?;

            match driver {
                Some(driver) => {
                    let target_url = file_path_to_url(
                        driver.identifier(),
                        &file_path,
                        parsed_url.query().unwrap_or(""),
                    );
                    driver.connect(target_url.as_str()).await
                }
                None => Err(Error::io(format!(
                    "{}: {:?}",
                    file_path.display(),
                    file_type.media_types()
                ))),
            }
        })
    }

    fn supports_file_type(&self, _file_type: &FileType) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsql_driver::Driver as _;
    use rsql_driver_test_utils::dataset_url;

    #[tokio::test]
    async fn test_file_driver_errors() {
        let driver = Driver;
        assert_eq!(driver.identifier(), "file");
        assert!(!driver.supports_file_type(FileType::from_bytes(b"")));
        assert!(
            driver
                .connect("file:///nonexistent_rsql_test_file")
                .await
                .is_err()
        );

        let url = dataset_url("file", "users.csv");
        // Without a CSV driver registered, connect returns unsupported media type error
        drop(driver.connect(&url).await);

        // Uppercase scheme should strip scheme case-insensitively without erroring on prefix match
        let upper_url = url.replacen("file:", "FILE:", 1);
        drop(driver.connect(&upper_url).await);

        // RFC 8089 file://localhost/... URL must delegate to a path without `localhost` host prefix
        let localhost_url = url.replacen("file:///", "file://localhost/", 1);
        let parsed = Url::parse(&localhost_url).expect("parse localhost file url");
        let resolved_path = parsed.to_file().expect("to_file");
        let delegated = file_path_to_url("csv", &resolved_path, parsed.query().unwrap_or(""));
        assert!(!delegated.starts_with("csv://localhost/"));
        let reparsed = Url::parse(&delegated).expect("reparse delegated");
        assert_eq!(reparsed.to_file().expect("roundtrip"), resolved_path);
    }
}
