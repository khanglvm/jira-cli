use crate::errors::AppResult;
use crate::utils::sanitize_file_token;
use chrono::{DateTime, Duration, Utc};
use serde_json::{Value, json};
use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct CacheStore {
    pub dir: PathBuf,
    pub ttl_days: i64,
    pub namespace: String,
}

impl CacheStore {
    pub fn new(dir: PathBuf, ttl_days: i64, namespace: &str) -> Self {
        Self {
            dir,
            ttl_days: if ttl_days <= 0 { 30 } else { ttl_days },
            namespace: sanitize_file_token(namespace),
        }
    }

    pub fn file_for(&self, key: &str) -> PathBuf {
        self.dir
            .join("cache")
            .join(&self.namespace)
            .join(format!("{}.json", sanitize_file_token(key)))
    }

    pub fn get(&self, key: &str, refresh: bool) -> AppResult<Option<Value>> {
        if refresh {
            return Ok(None);
        }
        let file = self.file_for(key);
        let raw = match std::fs::read_to_string(&file) {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let cached: Value = match serde_json::from_str(&raw) {
            Ok(v) => v,
            Err(_) => return Ok(None),
        };
        let Some(cached_at_str) = cached.get("cachedAt").and_then(Value::as_str) else {
            return Ok(None);
        };
        let Ok(cached_at) = DateTime::parse_from_rfc3339(cached_at_str) else {
            return Ok(None);
        };
        let cached_utc = cached_at.with_timezone(&Utc);
        let expires_at = cached_utc + Duration::days(self.ttl_days);
        if Utc::now() > expires_at {
            return Ok(None);
        }
        let mut val = cached.get("value").cloned().unwrap_or(Value::Null);
        if let Some(obj) = val.as_object_mut() {
            obj.insert(
                "cache".to_string(),
                json!({
                    "hit": true,
                    "key": key,
                    "file": file.to_string_lossy().to_string(),
                    "cachedAt": cached_at_str,
                    "expiresAt": expires_at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                }),
            );
        }
        Ok(Some(val))
    }

    pub fn set(&self, key: &str, mut value: Value) -> AppResult<Value> {
        let file = self.file_for(key);
        if let Some(parent) = file.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let now = Utc::now();
        let cached_at = now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let expires_at =
            (now + Duration::days(self.ttl_days)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let envelope = json!({
            "cachedAt": cached_at,
            "value": value,
        });
        std::fs::write(&file, format!("{}\n", serde_json::to_string_pretty(&envelope)?))?;
        if let Some(obj) = value.as_object_mut() {
            obj.insert(
                "cache".to_string(),
                json!({
                    "hit": false,
                    "key": key,
                    "file": file.to_string_lossy().to_string(),
                    "cachedAt": cached_at,
                    "expiresAt": expires_at,
                }),
            );
        }
        Ok(value)
    }
}
