use form_urlencoded::Serializer;
use rsql_driver::{Error, Result, TypedDriver, impl_dyn_driver};
use rsql_driver_jdbc::{Connection, Options};

#[derive(Clone, Copy, Debug, Default)]
pub struct Driver;

impl TypedDriver for Driver {
    type Connection = Connection;

    fn identifier(&self) -> &'static str {
        "h2"
    }

    async fn connect(&self, url: &str) -> Result<Self::Connection> {
        let options = options(url)?;
        Connection::new(url, options).await
    }
}

impl_dyn_driver!(Driver);

fn options(url: &str) -> Result<Options> {
    let database = if url.get(..3).is_some_and(|p| p.eq_ignore_ascii_case("h2:")) {
        url.get(3..).unwrap_or("")
    } else {
        return Err(Error::invalid_url("Expected h2:<database>"));
    };
    let (database, query) = database.split_once('?').unwrap_or((database, ""));
    let database = database.strip_prefix("//").unwrap_or(database);
    let database = if database.is_empty() {
        "mem:"
    } else {
        database
    };

    let mut allow_custom_classpath = false;
    let mut seen_allow_custom: Option<bool> = None;
    let mut forwarded = Serializer::new(String::new());
    for (key, value) in form_urlencoded::parse(query.as_bytes()) {
        if key == "allow_custom_classpath" {
            let parsed = match value.to_ascii_lowercase().as_str() {
                "true" | "1" => true,
                "false" | "0" => false,
                _ => {
                    return Err(Error::invalid_url(format!(
                        "Invalid H2 allow_custom_classpath value '{value}'; expected true or false"
                    )));
                }
            };
            if seen_allow_custom.is_some_and(|prev| prev != parsed) {
                return Err(Error::invalid_url(
                    "Conflicting duplicate H2 option 'allow_custom_classpath'",
                ));
            }
            seen_allow_custom = Some(parsed);
            allow_custom_classpath = parsed;
            continue;
        }
        if key.is_empty() && value.is_empty() {
            continue;
        }
        forwarded.append_pair(&key, &value);
    }
    let forwarded_query = forwarded.finish();

    #[cfg(not(target_family = "wasm"))]
    let (jdbc_url, default_dep_count) = (
        format!(
            "jdbc:h2:{database}?dependency=com.h2database:h2:{}&{forwarded_query}",
            crate::H2_VERSION
        ),
        1usize,
    );
    #[cfg(target_family = "wasm")]
    let (jdbc_url, default_dep_count) = (format!("jdbc:h2:{database}?{forwarded_query}"), 0usize);

    let mut options = if allow_custom_classpath {
        Options::parse(&jdbc_url)?
    } else {
        Options::parse_without_env_classpath(&jdbc_url)?
    };
    if !allow_custom_classpath
        && (options.dependencies.len() > default_dep_count || !options.classpath.is_empty())
    {
        return Err(Error::invalid_url(
            "Custom dependency/classpath parameters on h2: URLs are rejected by default; pass ?allow_custom_classpath=true to explicitly allow them",
        ));
    }
    if options.enable_native_access && !allow_custom_classpath && !options.allow_unsafe_h2 {
        return Err(Error::invalid_url(
            "enable_native_access=true on h2: URLs is rejected by default; pass ?allow_custom_classpath=true or ?allow_unsafe_h2=true to explicitly allow it",
        ));
    }
    options.driver = Some("org.h2.Driver".into());
    Ok(options)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsql_driver::FileType;

    #[test]
    fn identifier_and_file_type() {
        let driver = Driver;
        assert_eq!(TypedDriver::identifier(&driver), "h2");
        assert_eq!(rsql_driver::Driver::identifier(&driver), "h2");
        assert!(!rsql_driver::Driver::supports_file_type(
            &driver,
            FileType::from_bytes(b"SQLite format 3\0"),
        ));
    }

    #[test]
    fn urls() -> Result<()> {
        for url in ["h2:", "h2://"] {
            let options = options(url)?;
            assert_eq!(options.url, "jdbc:h2:mem:");
            assert_eq!(options.driver.as_deref(), Some("org.h2.Driver"));
            #[cfg(not(target_family = "wasm"))]
            assert_eq!(
                options
                    .dependencies
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>(),
                [format!("com.h2database:h2:{}", crate::H2_VERSION)]
            );
        }
        for database in [
            "mem:test;DB_CLOSE_DELAY=-1",
            "./test",
            "/tmp/test",
            "tcp://localhost/~/test",
        ] {
            assert_eq!(
                options(&format!("h2:{database}"))?.url,
                format!("jdbc:h2:{database}")
            );
        }
        assert_eq!(
            options("h2://?driver=other.Driver")?.driver.as_deref(),
            Some("org.h2.Driver")
        );
        assert!(options("jdbc:h2:mem:").is_err());
        assert!(
            options("h2:mem:test?dependency=example:extension:1.0").is_err(),
            "custom dependency should be rejected by default on h2:"
        );
        assert!(
            options("h2:mem:test?classpath=local.jar").is_err(),
            "custom classpath should be rejected by default on h2:"
        );
        assert!(
            options("h2:mem:test;INIT=RUNSCRIPT FROM 'evil.sql'").is_err(),
            "INIT should be rejected by default on h2:"
        );
        // Bypass regressions: percent-encoded keys, '?' before ';', and ungated native access
        assert!(
            options("h2:mem:test?%64ependency=group:artifact:1.0").is_err(),
            "percent-encoded dependency key must be rejected"
        );
        assert!(
            options("h2:mem:test?%63lasspath=/path/to/evil.jar").is_err(),
            "percent-encoded classpath key must be rejected"
        );
        assert!(
            options("h2:mem:test?enable_native_access=true").is_err(),
            "enable_native_access must be rejected by default on h2:"
        );
        assert!(
            options("h2:mem:test?x=1;INIT=RUNSCRIPT FROM 'evil.sql'").is_err(),
            "INIT after '?' must be rejected on h2:"
        );
        let options = options(
            "h2:mem:test;MODE=PostgreSQL?allow_custom_classpath=true&dependency=example:extension:1.0&classpath=local.jar",
        )?;
        assert_eq!(options.url, "jdbc:h2:mem:test;MODE=PostgreSQL");
        assert_eq!(
            options.dependencies.len(),
            if cfg!(target_family = "wasm") { 1 } else { 2 }
        );
        assert_eq!(options.classpath, [std::path::PathBuf::from("local.jar")]);

        // MEDIUM-24: case-insensitive H2: scheme prefix
        assert_eq!(super::options("H2:mem:test")?.url, "jdbc:h2:mem:test");
        assert_eq!(super::options("H2://")?.url, "jdbc:h2:mem:");

        // HIGH-10: UNC paths, reserved DOS device names, and conflicting duplicate flags
        assert!(super::options("h2:////attacker/share/db").is_err());
        assert!(super::options("h2:CON").is_err());
        assert!(super::options("h2:./NUL.mv.db").is_err());
        assert!(
            super::options("h2:mem:test?allow_custom_classpath=false&allow_custom_classpath=true")
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn rejects_h2_backslash_unescape_bypasses() -> Result<()> {
        for url in [
            r"h2:mem:test;\INIT=CREATE TABLE t(id INT)",
            r"h2:mem:test;I\NIT=R\UNSCRIPT FROM 'script.sql'",
            r"h2:mem:test;INIT\=CREATE TABLE t(id INT)",
            r"h2:mem:test;\AUTO_SERVER=TRUE",
            r"h2:mem:test;FILE_LOCK=\SOCKET",
            r"h2:mem:test;FILE\_LOCK=SOCKET",
            r"h2:mem:test;DB_CLOSE_DELAY=-1\\;INIT=SELECT 1",
            r"h2:mem:test;DB_CLOSE_DELAY=-1\;SELECT 1",
        ] {
            assert!(
                options(url).is_err(),
                "H2 backslash bypass must be rejected: {url}"
            );
        }

        assert_eq!(
            options(r"h2:C:\data\app_db;DB_CLOSE_DELAY=-1")?.url,
            r"jdbc:h2:C:\data\app_db;DB_CLOSE_DELAY=-1"
        );
        assert_eq!(
            options(r"h2:mem:test;USER=sa;PASSWORD=a\\b")?.url,
            r"jdbc:h2:mem:test;USER=sa;PASSWORD=a\\b"
        );
        assert_eq!(
            options(r"h2:mem:test;\INIT=SELECT 1?allow_unsafe_h2=true")?.url,
            r"jdbc:h2:mem:test;\INIT=SELECT 1"
        );
        Ok(())
    }
}
