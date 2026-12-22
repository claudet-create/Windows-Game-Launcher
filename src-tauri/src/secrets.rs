//! Secrets (tokens) live only in Windows Credential Manager. Keys are "<store>/<field>".

use std::collections::HashMap;
use std::sync::Mutex;

#[derive(Debug, thiserror::Error)]
#[error("credential store: {0}")]
pub struct SecretError(pub String);

pub trait SecretStore: Send + Sync {
    fn get(&self, key: &str) -> Result<Option<String>, SecretError>;
    fn set(&self, key: &str, value: &str) -> Result<(), SecretError>;
    fn delete(&self, key: &str) -> Result<(), SecretError>;
}

const SERVICE: &str = "WGL";

#[derive(Default)]
pub struct KeyringSecrets;

impl KeyringSecrets {
    pub fn new() -> Self {
        KeyringSecrets
    }

    fn entry(key: &str) -> Result<keyring::Entry, SecretError> {
        keyring::Entry::new(SERVICE, key).map_err(|e| SecretError(e.to_string()))
    }
}

impl SecretStore for KeyringSecrets {
    fn get(&self, key: &str) -> Result<Option<String>, SecretError> {
        match Self::entry(key)?.get_password() {
            Ok(v) => Ok(Some(v)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(SecretError(e.to_string())),
        }
    }

    fn set(&self, key: &str, value: &str) -> Result<(), SecretError> {
        Self::entry(key)?.set_password(value).map_err(|e| SecretError(e.to_string()))
    }

    fn delete(&self, key: &str) -> Result<(), SecretError> {
        match Self::entry(key)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(SecretError(e.to_string())),
        }
    }
}

/// In-memory store for tests.
#[derive(Default)]
pub struct MemorySecrets {
    map: Mutex<HashMap<String, String>>,
}

impl SecretStore for MemorySecrets {
    fn get(&self, key: &str) -> Result<Option<String>, SecretError> {
        Ok(self.map.lock().unwrap().get(key).cloned())
    }

    fn set(&self, key: &str, value: &str) -> Result<(), SecretError> {
        self.map.lock().unwrap().insert(key.to_string(), value.to_string());
        Ok(())
    }

    fn delete(&self, key: &str) -> Result<(), SecretError> {
        self.map.lock().unwrap().remove(key);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_secrets_round_trip() {
        let s = MemorySecrets::default();
        assert_eq!(s.get("epic/refresh_token").unwrap(), None);
        s.set("epic/refresh_token", "abc").unwrap();
        assert_eq!(s.get("epic/refresh_token").unwrap(), Some("abc".to_string()));
        s.delete("epic/refresh_token").unwrap();
        assert_eq!(s.get("epic/refresh_token").unwrap(), None);
    }

    #[test]
    fn deleting_a_missing_key_is_ok() {
        let s = MemorySecrets::default();
        assert!(s.delete("nope").is_ok());
    }

    #[test]
    #[ignore = "touches the real Windows Credential Manager"]
    fn keyring_secrets_round_trip() {
        let s = KeyringSecrets::new();
        let key = "test/wgl-selftest";
        s.set(key, "value-1").unwrap();
        assert_eq!(s.get(key).unwrap(), Some("value-1".to_string()));
        s.delete(key).unwrap();
        assert_eq!(s.get(key).unwrap(), None);
        assert!(s.delete(key).is_ok());
    }
}
