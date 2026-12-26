use file_type::FileType;
use rsql_driver::Error::IoError;
use rsql_driver::{BoxFuture, Connection, DriverManager, Result, UrlExtension};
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
            let file_name = parsed_url.to_file()?.to_string_lossy().to_string();
            let file_type =
                FileType::try_from_file(&file_name).map_err(|error| IoError(error.to_string()))?;
            let driver = DriverManager::get_by_file_type(file_type)?;

            match driver {
                Some(driver) => {
                    let scheme = format!("{}:", parsed_url.scheme());
                    let rest = url.strip_prefix(&scheme).unwrap_or(url);
                    let target_url = format!("{}:{rest}", driver.identifier());
                    driver.connect(target_url.as_str()).await
                }
                None => Err(IoError(format!(
                    "{file_name}: {:?}",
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
    }
}
