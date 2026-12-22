use crate::config::{AuthConfig, CredentialRef, Profile, resolve_path};
use crate::errors::{AppError, AppResult};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::path::Path;

const KEYCHAIN_SECRET_VERSION: u32 = 1;
const KEYCHAIN_SECRET_KIND: &str = "jira-cli.profile-auth";
const DEFAULT_KEYCHAIN_SERVICE: &str = "com.khanglvm.jira-cli";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeychainMode {
    Required,
    Optional,
    Disabled,
}

impl KeychainMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Required => "required",
            Self::Optional => "optional",
            Self::Disabled => "disabled",
        }
    }
}

pub fn keychain_mode() -> KeychainMode {
    let raw = std::env::var("JIRA_CLI_KEYCHAIN_MODE")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            std::env::var("JIRA_AGENT_KEYCHAIN_MODE")
                .ok()
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "required".to_string())
        .to_ascii_lowercase();
    match raw.as_str() {
        "optional" => KeychainMode::Optional,
        "disabled" => KeychainMode::Disabled,
        _ => KeychainMode::Required,
    }
}

fn service_name() -> String {
    std::env::var("JIRA_CLI_KEYCHAIN_SERVICE")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_KEYCHAIN_SERVICE.to_string())
}

fn config_scope(config_path: &Path) -> String {
    let resolved = resolve_path(config_path);
    let mut hasher = Sha256::new();
    hasher.update(resolved.to_string_lossy().as_bytes());
    let digest = hex::encode(hasher.finalize());
    digest[..16].to_string()
}

fn credential_ref(config_path: &Path, profile_id: &str, auth: &AuthConfig) -> CredentialRef {
    if let Some(ref existing) = auth.credential_ref {
        if !existing.service.is_empty() && !existing.account.is_empty() {
            return CredentialRef {
                service: existing.service.clone(),
                account: existing.account.clone(),
                schema_version: if existing.schema_version == 0 {
                    KEYCHAIN_SECRET_VERSION
                } else {
                    existing.schema_version
                },
            };
        }
    }
    CredentialRef {
        service: service_name(),
        account: format!("profile-auth:{}:{profile_id}", config_scope(config_path)),
        schema_version: KEYCHAIN_SECRET_VERSION,
    }
}

#[derive(Serialize, Deserialize)]
struct KeychainEnvelope {
    version: u32,
    kind: String,
    payload: KeychainPayload,
}

#[derive(Serialize, Deserialize)]
struct KeychainPayload {
    password: String,
}

fn encode_secret(password: &str) -> AppResult<String> {
    Ok(serde_json::to_string(&KeychainEnvelope {
        version: KEYCHAIN_SECRET_VERSION,
        kind: KEYCHAIN_SECRET_KIND.to_string(),
        payload: KeychainPayload {
            password: password.to_string(),
        },
    })?)
}

fn decode_secret(raw: &str) -> AppResult<String> {
    let parsed: KeychainEnvelope = serde_json::from_str(raw)?;
    if parsed.kind != KEYCHAIN_SECRET_KIND {
        return Err(AppError::generic("Unsupported keychain payload kind"));
    }
    Ok(parsed.payload.password)
}

fn is_not_found(err: &keyring::Error) -> bool {
    matches!(err, keyring::Error::NoEntry) || {
        let msg = err.to_string().to_ascii_lowercase();
        msg.contains("not found")
            || msg.contains("no matching")
            || msg.contains("could not be found")
    }
}

pub fn secure_profile_for_storage(
    config_path: &Path,
    profile_id: &str,
    profile: &Profile,
) -> AppResult<(Profile, Value)> {
    let mode = keychain_mode();
    let mut clone = profile.clone();
    let Some(password) = clone.auth.password.clone() else {
        return Ok((
            clone,
            json!({ "used": false, "mode": mode.as_str(), "reason": "no-sensitive-fields" }),
        ));
    };
    if mode == KeychainMode::Disabled {
        clone.auth.credential_store = Some("config-inline".to_string());
        return Ok((
            clone,
            json!({ "used": false, "mode": mode.as_str(), "reason": "disabled" }),
        ));
    }
    let cred_ref = credential_ref(config_path, profile_id, &clone.auth);
    let encoded = encode_secret(&password)?;
    let entry_res = keyring::Entry::new(&cred_ref.service, &cred_ref.account)
        .and_then(|entry| entry.set_password(&encoded));
    match entry_res {
        Ok(()) => {
            clone.auth.password = None;
            clone.auth.credential_store = Some("os-keychain".to_string());
            clone.auth.credential_ref = Some(cred_ref.clone());
            Ok((
                clone,
                json!({ "used": true, "mode": mode.as_str(), "ref": cred_ref }),
            ))
        }
        Err(err) => {
            if mode == KeychainMode::Optional {
                clone.auth.credential_store = Some("config-inline".to_string());
                return Ok((
                    clone,
                    json!({
                        "used": false,
                        "mode": mode.as_str(),
                        "reason": "store-failed-optional",
                        "keychainMessage": err.to_string(),
                    }),
                ));
            }
            Err(AppError::cli(
                "Failed to write Jira credentials to OS keychain",
                json!({
                    "code": "KEYCHAIN_ERROR",
                    "profileId": profile_id,
                    "keychainMessage": err.to_string(),
                }),
            ))
        }
    }
}

pub fn hydrate_profile_from_keychain(config_path: &Path, profile: &Profile) -> AppResult<Profile> {
    let mut clone = profile.clone();
    if clone.auth.password.as_deref().is_some_and(|p| !p.is_empty()) {
        return Ok(clone);
    }
    if clone.auth.auth_type != "basic" {
        return Ok(clone);
    }
    let profile_id = clone.id.clone().unwrap_or_default();
    if keychain_mode() == KeychainMode::Disabled {
        return Err(AppError::cli(
            "Profile requires OS keychain credentials but keychain mode is disabled",
            json!({
                "code": "KEYCHAIN_DISABLED",
                "profileId": profile_id,
            }),
        ));
    }
    let cred_ref = credential_ref(config_path, &profile_id, &clone.auth);
    let entry = keyring::Entry::new(&cred_ref.service, &cred_ref.account).map_err(|err| {
        AppError::cli(
            "Failed to read Jira credentials from OS keychain",
            json!({
                "code": "KEYCHAIN_ERROR",
                "profileId": profile_id,
                "keychainMessage": err.to_string(),
            }),
        )
    })?;
    match entry.get_password() {
        Ok(raw) => {
            let password = decode_secret(&raw).map_err(|err| {
                AppError::cli(
                    "Failed to read Jira credentials from OS keychain",
                    json!({
                        "code": "KEYCHAIN_ERROR",
                        "profileId": profile_id,
                        "keychainMessage": err.to_string(),
                    }),
                )
            })?;
            clone.auth.password = Some(password);
            Ok(clone)
        }
        Err(err) if is_not_found(&err) => Err(AppError::cli(
            "Profile credentials are missing in OS keychain",
            json!({
                "code": "KEYCHAIN_SECRET_NOT_FOUND",
                "profileId": profile_id,
                "service": cred_ref.service,
                "account": cred_ref.account,
            }),
        )),
        Err(err) => Err(AppError::cli(
            "Failed to read Jira credentials from OS keychain",
            json!({
                "code": "KEYCHAIN_ERROR",
                "profileId": profile_id,
                "keychainMessage": err.to_string(),
            }),
        )),
    }
}

pub fn remove_profile_from_keychain(
    config_path: &Path,
    profile_id: &str,
    profile: Option<&Profile>,
) -> AppResult<Value> {
    let Some(p) = profile else {
        return Ok(json!({ "removed": false, "reason": "inline-storage" }));
    };
    if p.auth.credential_store.as_deref() == Some("config-inline") {
        return Ok(json!({ "removed": false, "reason": "inline-storage" }));
    }
    let cred_ref = credential_ref(config_path, profile_id, &p.auth);
    let entry = keyring::Entry::new(&cred_ref.service, &cred_ref.account).map_err(|err| {
        AppError::cli(
            "Failed to delete Jira credentials from OS keychain",
            json!({
                "code": "KEYCHAIN_ERROR",
                "profileId": profile_id,
                "keychainMessage": err.to_string(),
            }),
        )
    })?;
    match entry.delete_credential() {
        Ok(()) => Ok(json!({
            "removed": true,
            "service": cred_ref.service,
            "account": cred_ref.account,
        })),
        Err(err) if is_not_found(&err) => Ok(json!({
            "removed": false,
            "reason": "not-found",
            "service": cred_ref.service,
            "account": cred_ref.account,
        })),
        Err(err) => Err(AppError::cli(
            "Failed to delete Jira credentials from OS keychain",
            json!({
                "code": "KEYCHAIN_ERROR",
                "profileId": profile_id,
                "keychainMessage": err.to_string(),
            }),
        )),
    }
}
