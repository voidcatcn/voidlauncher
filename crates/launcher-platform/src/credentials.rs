use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use thiserror::Error;

const DEFAULT_SERVICE: &str = "dev.voidlauncher.app";

#[derive(Debug, Error)]
pub enum CredentialError {
    #[error("system credential store is unavailable: {0}")]
    Unavailable(String),
    #[error("credential operation failed: {0}")]
    Backend(String),
}

/// Minimal secret store. Account metadata never lives here.
pub trait CredentialStore: Send + Sync {
    fn set(&self, key: &str, secret: &str) -> Result<(), CredentialError>;
    fn get(&self, key: &str) -> Result<Option<String>, CredentialError>;
    fn delete(&self, key: &str) -> Result<(), CredentialError>;
}

/// OS-backed credential store using Windows Credential Manager, macOS
/// Keychain, or Linux Secret Service.
#[derive(Debug, Clone)]
pub struct KeyringCredentialStore {
    service: String,
}

impl Default for KeyringCredentialStore {
    fn default() -> Self {
        Self::new(DEFAULT_SERVICE)
    }
}

impl KeyringCredentialStore {
    pub fn new(service: impl Into<String>) -> Self {
        Self {
            service: service.into(),
        }
    }

    fn entry(&self, key: &str) -> Result<keyring::Entry, CredentialError> {
        keyring::Entry::new(&self.service, key)
            .map_err(|error| CredentialError::Unavailable(error.to_string()))
    }
}

impl CredentialStore for KeyringCredentialStore {
    fn set(&self, key: &str, secret: &str) -> Result<(), CredentialError> {
        self.entry(key)?
            .set_password(secret)
            .map_err(map_keyring_error)
    }

    fn get(&self, key: &str) -> Result<Option<String>, CredentialError> {
        match self.entry(key)?.get_password() {
            Ok(secret) => Ok(Some(secret)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(error) => Err(map_keyring_error(error)),
        }
    }

    fn delete(&self, key: &str) -> Result<(), CredentialError> {
        match self.entry(key)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(error) => Err(map_keyring_error(error)),
        }
    }
}

fn map_keyring_error(error: keyring::Error) -> CredentialError {
    match error {
        keyring::Error::NoStorageAccess(_) | keyring::Error::PlatformFailure(_) => {
            CredentialError::Unavailable(error.to_string())
        }
        other => CredentialError::Backend(other.to_string()),
    }
}

/// Deterministic in-memory store used by tests and by callers that need an
/// explicit session-only fallback.
#[derive(Debug, Clone, Default)]
pub struct MemoryCredentialStore {
    values: Arc<Mutex<HashMap<String, String>>>,
}

impl CredentialStore for MemoryCredentialStore {
    fn set(&self, key: &str, secret: &str) -> Result<(), CredentialError> {
        self.values
            .lock()
            .map_err(|_| CredentialError::Backend("credential mutex poisoned".into()))?
            .insert(key.to_owned(), secret.to_owned());
        Ok(())
    }

    fn get(&self, key: &str) -> Result<Option<String>, CredentialError> {
        Ok(self
            .values
            .lock()
            .map_err(|_| CredentialError::Backend("credential mutex poisoned".into()))?
            .get(key)
            .cloned())
    }

    fn delete(&self, key: &str) -> Result<(), CredentialError> {
        self.values
            .lock()
            .map_err(|_| CredentialError::Backend("credential mutex poisoned".into()))?
            .remove(key);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_store_round_trips_secret() {
        let store = MemoryCredentialStore::default();
        assert_eq!(store.get("account").expect("get"), None);
        store.set("account", "secret").expect("set");
        assert_eq!(
            store.get("account").expect("get").as_deref(),
            Some("secret")
        );
        store.delete("account").expect("delete");
        assert_eq!(store.get("account").expect("get"), None);
    }
}
