//! Secure secret storage backed by the operating system keystore.

use anyhow::{Context, Result};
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
}

impl SecretStore for OsKeystore {
    #[cfg(not(target_family = "wasm"))]
    fn set_secret(&self, profile: &str, secret: &str) -> Result<()> {
        let account = Self::account_key(profile);
        let entry = keyring::v1::Entry::new(&self.service, &account)
            .with_context(|| format!("Failed to open OS keystore entry for profile '{profile}'"))?;
        entry.set_password(secret).with_context(|| {
            format!("Failed to store secret in OS keystore for profile '{profile}'")
        })
    }

    #[cfg(target_family = "wasm")]
    fn set_secret(&self, _profile: &str, _secret: &str) -> Result<()> {
        anyhow::bail!("OS keystore is not supported on WebAssembly targets")
    }

    #[cfg(not(target_family = "wasm"))]
    fn get_secret(&self, profile: &str) -> Result<Option<String>> {
        let account = Self::account_key(profile);
        let entry = keyring::v1::Entry::new(&self.service, &account)
            .with_context(|| format!("Failed to open OS keystore entry for profile '{profile}'"))?;
        match entry.get_password() {
            Ok(secret) => Ok(Some(secret)),
            Err(keyring::v1::Error::NoEntry) => Ok(None),
            Err(error) => Err(error).with_context(|| {
                format!("Failed to read secret from OS keystore for profile '{profile}'")
            }),
        }
    }

    #[cfg(target_family = "wasm")]
    fn get_secret(&self, _profile: &str) -> Result<Option<String>> {
        anyhow::bail!("OS keystore is not supported on WebAssembly targets")
    }

    #[cfg(not(target_family = "wasm"))]
    fn delete_secret(&self, profile: &str) -> Result<()> {
        let account = Self::account_key(profile);
        let entry = keyring::v1::Entry::new(&self.service, &account)
            .with_context(|| format!("Failed to open OS keystore entry for profile '{profile}'"))?;
        match entry.delete_credential() {
            Ok(()) | Err(keyring::v1::Error::NoEntry) => Ok(()),
            Err(error) => Err(error).with_context(|| {
                format!("Failed to delete secret from OS keystore for profile '{profile}'")
            }),
        }
    }

    #[cfg(target_family = "wasm")]
    fn delete_secret(&self, _profile: &str) -> Result<()> {
        anyhow::bail!("OS keystore is not supported on WebAssembly targets")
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
}
