//! API keys live in the OS credential store (Windows Credential Manager),
//! never in the settings file and never sent to the UI.
//!
//! Lookups are cached in memory so hot paths (opening the popup, running a
//! shortcut, opening Settings) don't hit Credential Manager repeatedly.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

const SERVICE: &str = "app.clear.writer";

fn cache() -> &'static Mutex<HashMap<String, Option<String>>> {
    static CACHE: OnceLock<Mutex<HashMap<String, Option<String>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn entry(provider: &str) -> Result<keyring::Entry, String> {
    keyring::Entry::new(SERVICE, provider).map_err(|e| e.to_string())
}

pub fn get(provider: &str) -> Option<String> {
    {
        let map = cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cached) = map.get(provider) {
            return cached.clone();
        }
    }
    let loaded = entry(provider)
        .ok()
        .and_then(|e| e.get_password().ok())
        .filter(|k| !k.trim().is_empty());
    let mut map = cache().lock().unwrap_or_else(|e| e.into_inner());
    map.insert(provider.to_string(), loaded.clone());
    loaded
}

pub fn has(provider: &str) -> bool {
    get(provider).is_some()
}

pub fn set(provider: &str, key: &str) -> Result<(), String> {
    let key = key.trim();
    if key.is_empty() {
        return Err("The key is empty.".into());
    }
    entry(provider)?
        .set_password(key)
        .map_err(|e| format!("Couldn't save the key: {e}"))?;
    let mut map = cache().lock().unwrap_or_else(|e| e.into_inner());
    map.insert(provider.to_string(), Some(key.to_string()));
    Ok(())
}

pub fn delete(provider: &str) -> Result<(), String> {
    match entry(provider)?.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => {
            let mut map = cache().lock().unwrap_or_else(|e| e.into_inner());
            map.insert(provider.to_string(), None);
            Ok(())
        }
        Err(e) => Err(format!("Couldn't remove the key: {e}")),
    }
}

pub fn service_name() -> &'static str {
    SERVICE
}
