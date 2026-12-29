//! Secure secret storage backed by the operating system keystore.

use crate::{Error, Result};
use std::collections::BTreeMap;
use std::fmt::Debug;
use std::sync::Mutex;

const DEFAULT_KEYSTORE_SERVICE: &str = "rsql";

/// Abstraction over secret storage for named connection profiles.
pub trait SecretStore: Debug + Send + Sync {
    /// Stores or updates the secret for `profile`.
    ///
    /// # Errors
    ///
    /// Returns an error if the underlying keystore rejects or fails to persist the secret.
    fn set_secret(&self, profile: &str, secret: &str) -> Result<()>;

    /// Retrieves the secret stored for `profile`, or `Ok(None)` if no entry exists.
    ///
    /// # Errors
    ///
    /// Returns an error if the underlying keystore cannot be queried.
    fn get_secret(&self, profile: &str) -> Result<Option<String>>;

    /// Deletes any secret stored for `profile`. Succeeds silently if no entry exists.
    ///
    /// # Errors
    ///
    /// Returns an error if the underlying keystore fails to delete the entry.
    fn delete_secret(&self, profile: &str) -> Result<()>;
}

/// Operating system keystore backed by macOS Keychain, Windows Credential Manager, or Linux
/// Secret Service.
#[derive(Clone, Debug)]
pub struct OsKeystore {
    service: String,
}

impl Default for OsKeystore {
    fn default() -> Self {
        Self::new()
    }
}

impl OsKeystore {
    /// Creates an [`OsKeystore`] using the default `"rsql"` service name.
    #[must_use]
    pub fn new() -> Self {
        Self::with_service(DEFAULT_KEYSTORE_SERVICE)
    }

    /// Creates an [`OsKeystore`] using a custom service identifier.
    pub fn with_service<S: Into<String>>(service: S) -> Self {
        Self {
            service: service.into(),
        }
    }

    fn account_key(profile: &str) -> String {
        format!("profile:{profile}")
    }

    #[cfg(not(target_family = "wasm"))]
    fn open_entry(&self, profile: &str) -> Result<keyring::v1::Entry> {
        let account = Self::account_key(profile);
        map_open_entry(profile, keyring::v1::Entry::new(&self.service, &account))
    }
}

#[cfg(not(target_family = "wasm"))]
fn map_keystore_error(action: &str, profile: &str, error: &keyring::v1::Error) -> Error {
    Error::Keystore(format!(
        "Failed to {action} for profile '{profile}': {error}"
    ))
}

#[cfg(not(target_family = "wasm"))]
fn map_open_entry<T>(profile: &str, result: keyring::v1::Result<T>) -> Result<T> {
    result.map_err(|error| map_keystore_error("open OS keystore entry", profile, &error))
}

#[cfg(not(target_family = "wasm"))]
fn map_set_secret(profile: &str, result: keyring::v1::Result<()>) -> Result<()> {
    result.map_err(|error| map_keystore_error("store secret in OS keystore", profile, &error))
}

#[cfg(not(target_family = "wasm"))]
fn map_get_secret(profile: &str, result: keyring::v1::Result<String>) -> Result<Option<String>> {
    match result {
        Ok(secret) => Ok(Some(secret)),
        Err(keyring::v1::Error::NoEntry) => Ok(None),
        Err(error) => Err(map_keystore_error(
            "read secret from OS keystore",
            profile,
            &error,
        )),
    }
}

#[cfg(not(target_family = "wasm"))]
fn map_delete_secret(profile: &str, result: keyring::v1::Result<()>) -> Result<()> {
    match result {
        Ok(()) | Err(keyring::v1::Error::NoEntry) => Ok(()),
        Err(error) => Err(map_keystore_error(
            "delete secret from OS keystore",
            profile,
            &error,
        )),
    }
}

impl SecretStore for OsKeystore {
    #[cfg(not(target_family = "wasm"))]
    fn set_secret(&self, profile: &str, secret: &str) -> Result<()> {
        map_set_secret(profile, self.open_entry(profile)?.set_password(secret))
    }

    #[cfg(target_family = "wasm")]
    fn set_secret(&self, _profile: &str, _secret: &str) -> Result<()> {
        Err(Error::Keystore(
            "OS keystore is not supported on WebAssembly targets".to_string(),
        ))
    }

    #[cfg(not(target_family = "wasm"))]
    fn get_secret(&self, profile: &str) -> Result<Option<String>> {
        map_get_secret(profile, self.open_entry(profile)?.get_password())
    }

    #[cfg(target_family = "wasm")]
    fn get_secret(&self, _profile: &str) -> Result<Option<String>> {
        Err(Error::Keystore(
            "OS keystore is not supported on WebAssembly targets".to_string(),
        ))
    }

    #[cfg(not(target_family = "wasm"))]
    fn delete_secret(&self, profile: &str) -> Result<()> {
        map_delete_secret(profile, self.open_entry(profile)?.delete_credential())
    }

    #[cfg(target_family = "wasm")]
    fn delete_secret(&self, _profile: &str) -> Result<()> {
        Err(Error::Keystore(
            "OS keystore is not supported on WebAssembly targets".to_string(),
        ))
    }
}

/// In-memory [`SecretStore`] implementation intended for testing.
#[derive(Debug, Default)]
pub struct MemoryKeystore {
    secrets: Mutex<BTreeMap<String, String>>,
}

impl MemoryKeystore {
    /// Creates an empty [`MemoryKeystore`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

impl SecretStore for MemoryKeystore {
    fn set_secret(&self, profile: &str, secret: &str) -> Result<()> {
        self.secrets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(profile.to_string(), secret.to_string());
        Ok(())
    }

    fn get_secret(&self, profile: &str) -> Result<Option<String>> {
        let secret = self
            .secrets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(profile)
            .cloned();
        Ok(secret)
    }

    fn delete_secret(&self, profile: &str) -> Result<()> {
        self.secrets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(profile);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_memory_keystore_roundtrip() -> Result<()> {
        let store = MemoryKeystore::new();
        assert_eq!(store.get_secret("prod")?, None);

        store.set_secret("prod", "s3cr3t")?;
        assert_eq!(store.get_secret("prod")?.as_deref(), Some("s3cr3t"));

        store.set_secret("prod", "updated")?;
        assert_eq!(store.get_secret("prod")?.as_deref(), Some("updated"));

        store.delete_secret("prod")?;
        assert_eq!(store.get_secret("prod")?, None);

        // Deleting a missing entry succeeds silently
        store.delete_secret("prod")?;
        Ok(())
    }

    #[test]
    fn test_os_keystore_account_key() {
        assert_eq!(OsKeystore::account_key("analytics"), "profile:analytics");
        let store = OsKeystore::default();
        assert_eq!(store.service, DEFAULT_KEYSTORE_SERVICE);
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn test_os_keystore_open_entry_and_result_mapping() -> Result<()> {
        let store = OsKeystore::with_service("rsql-unit-test");
        if let Err(error) = store.open_entry("analytics") {
            assert!(
                error
                    .to_string()
                    .contains("Failed to open OS keystore entry for profile 'analytics'")
            );
        }

        let open_err = map_open_entry::<()>("analytics", Err(keyring::v1::Error::NoDefaultStore))
            .expect_err("expected open error");
        assert!(
            open_err
                .to_string()
                .contains("Failed to open OS keystore entry for profile 'analytics'")
        );

        map_set_secret("analytics", Ok(()))?;
        let set_err = map_set_secret("analytics", Err(keyring::v1::Error::NoDefaultStore))
            .expect_err("expected set error");
        assert!(
            set_err
                .to_string()
                .contains("Failed to store secret in OS keystore for profile 'analytics'")
        );

        assert_eq!(
            map_get_secret("analytics", Ok("s3cr3t".to_string()))?,
            Some("s3cr3t".to_string())
        );
        assert_eq!(
            map_get_secret("analytics", Err(keyring::v1::Error::NoEntry))?,
            None
        );
        let get_err = map_get_secret("analytics", Err(keyring::v1::Error::NoDefaultStore))
            .expect_err("expected get error");
        assert!(
            get_err
                .to_string()
                .contains("Failed to read secret from OS keystore for profile 'analytics'")
        );

        map_delete_secret("analytics", Ok(()))?;
        map_delete_secret("analytics", Err(keyring::v1::Error::NoEntry))?;
        let del_err = map_delete_secret("analytics", Err(keyring::v1::Error::NoDefaultStore))
            .expect_err("expected delete error");
        assert!(
            del_err
                .to_string()
                .contains("Failed to delete secret from OS keystore for profile 'analytics'")
        );
        Ok(())
    }
}
