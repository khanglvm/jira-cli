use crate::errors::{AppError, AppResult};
use crate::utils::{home_dir, parse_csv, redact_secret};
use crate::wiki_text::SUPPLEMENTARY_CHARACTER_MODES;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use url::Url;

pub const CONFIG_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CredentialRef {
    pub service: String,
    pub account: String,
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
}

fn default_schema_version() -> u32 {
    1
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthConfig {
    #[serde(rename = "type", default = "default_auth_type")]
    pub auth_type: String,
    pub username: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credential_store: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credential_ref: Option<CredentialRef>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

fn default_auth_type() -> String {
    "basic".to_string()
}

/// Optional neutral connectivity/VPN preflight gate executed by the runtime daemon
/// before polling Jira, allowing corporate networks (VPNs, tunnels, zero-trust proxies)
/// to pause cleanly without hardcoding any vendor logic inside jira-cli.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreflightConfig {
    pub command: Vec<String>,
    #[serde(default)]
    pub expect_exit: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub needs_user_exit: Option<i32>,
    #[serde(default = "default_preflight_cooldown_ms")]
    pub cooldown_ms: u64,
    #[serde(default = "default_preflight_timeout_ms")]
    pub timeout_ms: u64,
}

fn default_preflight_cooldown_ms() -> u64 {
    30_000
}

fn default_preflight_timeout_ms() -> u64 {
    5_000
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Profile {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default)]
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default)]
    pub keywords: Vec<String>,
    pub base_url: String,
    #[serde(default = "default_api_version")]
    pub api_version: String,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supplementary_characters: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preflight: Option<PreflightConfig>,
    pub auth: AuthConfig,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

fn default_api_version() -> String {
    "2".to_string()
}

fn default_timeout_ms() -> u64 {
    30_000
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Config {
    #[serde(default = "default_config_version")]
    pub version: u32,
    #[serde(default)]
    pub default_profile: Option<String>,
    #[serde(default)]
    pub profiles: BTreeMap<String, Profile>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

fn default_config_version() -> u32 {
    CONFIG_VERSION
}

impl Default for Config {
    fn default() -> Self {
        Self {
            version: CONFIG_VERSION,
            default_profile: None,
            profiles: BTreeMap::new(),
            extra: BTreeMap::new(),
        }
    }
}

pub fn default_config_path() -> PathBuf {
    if let Ok(v) = std::env::var("JIRA_CLI_CONFIG") {
        if !v.trim().is_empty() {
            return resolve_path(Path::new(&v));
        }
    }
    if let Ok(v) = std::env::var("JIRA_AGENT_CONFIG") {
        if !v.trim().is_empty() {
            return resolve_path(Path::new(&v));
        }
    }
    home_dir().join(".config").join("jira-cli").join("config.json")
}

pub fn default_tmp_dir() -> PathBuf {
    if let Ok(v) = std::env::var("JIRA_CLI_TMP_DIR") {
        if !v.trim().is_empty() {
            return resolve_path(Path::new(&v));
        }
    }
    if let Ok(v) = std::env::var("JIRA_AGENT_TMP_DIR") {
        if !v.trim().is_empty() {
            return resolve_path(Path::new(&v));
        }
    }
    home_dir().join(".cache").join("jira-cli").join("tmp")
}

pub fn default_cache_dir() -> PathBuf {
    if let Ok(v) = std::env::var("JIRA_CLI_CACHE_DIR") {
        if !v.trim().is_empty() {
            return resolve_path(Path::new(&v));
        }
    }
    if let Ok(v) = std::env::var("JIRA_AGENT_CACHE_DIR") {
        if !v.trim().is_empty() {
            return resolve_path(Path::new(&v));
        }
    }
    home_dir().join(".cache").join("jira-cli")
}

pub fn default_daemon_socket(cache_dir: &Path) -> PathBuf {
    if let Ok(v) = std::env::var("JIRA_CLI_DAEMON_SOCKET") {
        if !v.trim().is_empty() {
            return resolve_path(Path::new(&v));
        }
    }
    cache_dir.join("daemon.sock")
}

pub fn resolve_path(p: &Path) -> PathBuf {
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(p)
    }
}

pub fn load_config(config_path: &Path) -> AppResult<Config> {
    match std::fs::read_to_string(config_path) {
        Ok(raw) => {
            let mut parsed: Config = serde_json::from_str(&raw).map_err(|e| {
                AppError::generic(format!(
                    "Failed to read config {}: {e}",
                    config_path.display()
                ))
            })?;
            if parsed.version == 0 {
                parsed.version = CONFIG_VERSION;
            }
            Ok(parsed)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
        Err(e) => Err(AppError::generic(format!(
            "Failed to read config {}: {e}",
            config_path.display()
        ))),
    }
}

pub fn save_config(config_path: &Path, config: &Config) -> AppResult<()> {
    if let Some(parent) = config_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut sanitized = config.clone();
    for profile in sanitized.profiles.values_mut() {
        profile.id = None;
    }
    let body = format!("{}\n", serde_json::to_string_pretty(&sanitized)?);
    // Atomic write with 0600 permissions
    let tmp = config_path.with_extension(format!("json.{}.tmp", std::process::id()));
    std::fs::write(&tmp, &body)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
    }
    std::fs::rename(&tmp, config_path)?;
    Ok(())
}

pub fn normalize_base_url(base_url: &str) -> AppResult<String> {
    let raw = base_url.trim();
    if raw.is_empty() {
        return Err(AppError::generic("baseUrl is required"));
    }
    let with_scheme = if raw.contains("://") {
        raw.to_string()
    } else {
        format!("https://{raw}")
    };
    let mut parsed = Url::parse(&with_scheme)
        .map_err(|e| AppError::generic(format!("Invalid baseUrl: {e}")))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(AppError::generic("baseUrl must start with http:// or https://"));
    }
    parsed.set_query(None);
    parsed.set_fragment(None);
    let path_str = parsed.path().to_string();
    let re = regex::Regex::new(r"(?i)/rest/api/\d+/?$").unwrap();
    let stripped = re.replace(&path_str, "");
    parsed.set_path(&stripped);
    Ok(parsed.to_string().trim_end_matches('/').to_string())
}

pub struct BuildProfileInput {
    pub id: String,
    pub name: Option<String>,
    pub description: Option<String>,
    pub keywords: Option<String>,
    pub base_url: String,
    pub username: String,
    pub password: String,
    pub api_version: Option<String>,
    pub timeout_ms: Option<u64>,
    pub supplementary_characters: Option<String>,
    pub preflight: Option<PreflightConfig>,
}

pub fn build_profile(input: BuildProfileInput) -> AppResult<Profile> {
    if input.id.trim().is_empty() {
        return Err(AppError::generic("profile id is required"));
    }
    let normalized = normalize_base_url(&input.base_url)?;
    if input.username.trim().is_empty() {
        return Err(AppError::generic("username is required"));
    }
    if input.password.is_empty() {
        return Err(AppError::generic("password is required"));
    }
    if let Some(ref mode) = input.supplementary_characters {
        if !SUPPLEMENTARY_CHARACTER_MODES.contains(&mode.as_str()) {
            return Err(AppError::generic(format!(
                "supplementaryCharacters must be one of: {}",
                SUPPLEMENTARY_CHARACTER_MODES.join(", ")
            )));
        }
    }
    Ok(Profile {
        id: None,
        name: input
            .name
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| input.id.clone()),
        description: input.description.filter(|s| !s.is_empty()),
        keywords: input.keywords.as_deref().map(parse_csv).unwrap_or_default(),
        base_url: normalized,
        api_version: input
            .api_version
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "2".to_string()),
        timeout_ms: input.timeout_ms.unwrap_or(30_000),
        supplementary_characters: input.supplementary_characters.filter(|s| !s.is_empty()),
        preflight: input.preflight,
        auth: AuthConfig {
            auth_type: "basic".to_string(),
            username: input.username,
            password: Some(input.password),
            credential_store: None,
            credential_ref: None,
            extra: BTreeMap::new(),
        },
        extra: BTreeMap::new(),
    })
}

pub fn list_profiles(config: &Config) -> Vec<(String, Profile)> {
    config
        .profiles
        .iter()
        .map(|(id, p)| {
            let mut copy = p.clone();
            copy.id = Some(id.clone());
            (id.clone(), copy)
        })
        .collect()
}

pub fn get_profile(config: &Config, explicit_id: Option<&str>) -> AppResult<Profile> {
    if let Some(id) = explicit_id.filter(|s| !s.is_empty()) {
        if let Some(p) = config.profiles.get(id) {
            let mut copy = p.clone();
            copy.id = Some(id.to_string());
            return Ok(copy);
        }
        let available: Vec<&String> = config.profiles.keys().collect();
        return Err(AppError::cli(
            format!("Profile not found: {id}"),
            json!({
                "code": "PROFILE_NOT_FOUND",
                "profileId": id,
                "availableProfiles": available,
            }),
        ));
    }
    if let Some(ref def_id) = config.default_profile {
        if let Some(p) = config.profiles.get(def_id) {
            let mut copy = p.clone();
            copy.id = Some(def_id.clone());
            return Ok(copy);
        }
    }
    if config.profiles.len() == 1 {
        let (id, p) = config.profiles.iter().next().unwrap();
        let mut copy = p.clone();
        copy.id = Some(id.clone());
        return Ok(copy);
    }
    if config.profiles.len() > 1 {
        let ids: Vec<&String> = config.profiles.keys().collect();
        return Err(AppError::cli(
            "Profile selection required: multiple Jira profiles are saved and no default profile is set. Use --profile <id> or `jira-cli profile use <id>`.",
            json!({
                "code": "PROFILE_SELECTION_REQUIRED",
                "availableProfiles": ids,
            }),
        ));
    }
    Err(AppError::cli(
        "No Jira profiles configured. Use `jira-cli profile add <id> ...` first.",
        json!({ "code": "PROFILE_NOT_CONFIGURED" }),
    ))
}

pub fn redact_profile(profile: &Profile, id: Option<&str>) -> Value {
    let mut copy = profile.clone();
    if let Some(id_val) = id {
        copy.id = Some(id_val.to_string());
    }
    if copy.auth.password.is_some() {
        copy.auth.password = Some("***".to_string());
    }
    if let Some(ref mut cred_ref) = copy.auth.credential_ref {
        cred_ref.account = redact_secret(&cred_ref.account);
    }
    serde_json::to_value(copy).unwrap_or(Value::Object(Map::new()))
}
