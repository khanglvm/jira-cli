use crate::errors::{AppError, AppResult};
use crate::utils::sanitize_file_token;
use chrono::{DateTime, Duration, Utc};
use redact_core::{JsonPolicy, Masker};
use serde_json::{Value, json};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

#[derive(Clone)]
pub struct ResultStore {
    pub tmp_dir: PathBuf,
    pub mode: String,
    pub inline_max_bytes: usize,
    pub pretty: bool,
    pub masker: Option<Arc<Masker>>,
}

impl std::fmt::Debug for ResultStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResultStore")
            .field("tmp_dir", &self.tmp_dir)
            .field("mode", &self.mode)
            .field("inline_max_bytes", &self.inline_max_bytes)
            .field("pretty", &self.pretty)
            .field("masker_enabled", &self.masker.is_some())
            .finish()
    }
}

fn jira_json_policy() -> JsonPolicy {
    let mut policy = JsonPolicy::safe_defaults();
    for field in [
        "self",
        "avatarUrls",
        "created",
        "updated",
        "status",
        "issueType",
        "priority",
        "projectKey",
        "issueKey",
        "file",
        "hint",
        "tool",
        "mode",
        "ok",
        "stored",
    ] {
        policy.exclude_fields.push(field.into());
    }
    policy
}

impl ResultStore {
    pub fn new(tmp_dir: PathBuf, mode: String, inline_max_bytes: usize, pretty: bool) -> Self {
        Self {
            tmp_dir,
            mode,
            inline_max_bytes,
            pretty,
            masker: None,
        }
    }

    pub fn with_masker(mut self, masker: Option<Arc<Masker>>) -> Self {
        self.masker = masker;
        self
    }

    pub fn emit(&self, value: &Value, label: &str) -> AppResult<()> {
        let mut owned;
        let value = if let Some(ref masker) = self.masker {
            owned = value.clone();
            let report = masker.mask_json(&mut owned, &jira_json_policy());
            if let Some(summary) = report.summary_line() {
                eprintln!("{summary}");
            }
            &owned
        } else {
            value
        };
        let serialized = if self.pretty {
            serde_json::to_string_pretty(value)?
        } else {
            serde_json::to_string(value)?
        };
        let bytes = serialized.len();
        let should_store =
            self.mode == "file" || (self.mode == "auto" && bytes > self.inline_max_bytes);
        if !should_store {
            let mut stdout = std::io::stdout().lock();
            writeln!(stdout, "{serialized}")?;
            return Ok(());
        }
        let file = self.write(value, label, "json")?;
        let file_str = file.to_string_lossy().to_string();
        let file_json = serde_json::to_string(&file_str)?;
        let envelope = json!({
            "ok": true,
            "stored": true,
            "file": file_str,
            "bytes": bytes,
            "hint": format!("Inspect with jq '.' {file_json} | head"),
        });
        let out = if self.pretty {
            serde_json::to_string_pretty(&envelope)?
        } else {
            serde_json::to_string(&envelope)?
        };
        let mut stdout = std::io::stdout().lock();
        writeln!(stdout, "{out}")?;
        Ok(())
    }

    pub fn write(&self, value: &Value, label: &str, ext: &str) -> AppResult<PathBuf> {
        std::fs::create_dir_all(&self.tmp_dir)?;
        let ts = Utc::now()
            .format("%Y-%m-%dT%H-%M-%S-%3fZ")
            .to_string();
        let clean_label = sanitize_file_token(label);
        let file = self.tmp_dir.join(format!("{ts}-{clean_label}.{ext}"));
        let serialized = if self.pretty {
            serde_json::to_string_pretty(value)?
        } else {
            serde_json::to_string(value)?
        };
        std::fs::write(&file, format!("{serialized}\n"))?;
        Ok(file)
    }

    pub fn list(&self) -> AppResult<Vec<Value>> {
        std::fs::create_dir_all(&self.tmp_dir)?;
        let mut items: Vec<(String, Value)> = Vec::new();
        for entry in std::fs::read_dir(&self.tmp_dir)? {
            let entry = entry?;
            let meta = entry.metadata()?;
            if !meta.is_file() {
                continue;
            }
            let file = entry.path();
            let modified: DateTime<Utc> = meta
                .modified()
                .map(DateTime::<Utc>::from)
                .unwrap_or_else(|_| Utc::now());
            let modified_iso = modified.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
            items.push((
                modified_iso.clone(),
                json!({
                    "name": entry.file_name().to_string_lossy().to_string(),
                    "file": file.to_string_lossy().to_string(),
                    "bytes": meta.len(),
                    "modifiedAt": modified_iso,
                }),
            ));
        }
        items.sort_by(|a, b| b.0.cmp(&a.0));
        Ok(items.into_iter().map(|(_, v)| v).collect())
    }

    pub fn read(&self, file_path: &str) -> AppResult<(PathBuf, String)> {
        let full = self.resolve(file_path)?;
        let content = std::fs::read_to_string(&full)?;
        Ok((full, content))
    }

    pub fn gc(&self, max_age_hours: i64) -> AppResult<Value> {
        let cutoff = Utc::now() - Duration::hours(max_age_hours);
        let files = self.list()?;
        let mut removed = Vec::new();
        for item in &files {
            if let (Some(modified_str), Some(file_str)) = (
                item.get("modifiedAt").and_then(Value::as_str),
                item.get("file").and_then(Value::as_str),
            ) {
                if let Ok(modified) = DateTime::parse_from_rfc3339(modified_str) {
                    if modified.with_timezone(&Utc) <= cutoff {
                        let _ = std::fs::remove_file(file_str);
                        removed.push(Value::String(file_str.to_string()));
                    }
                }
            }
        }
        let removed_count = removed.len();
        let kept_count = files.len().saturating_sub(removed_count);
        Ok(json!({
            "removed": removed,
            "removedCount": removed_count,
            "keptCount": kept_count,
        }))
    }

    pub fn resolve(&self, file_path: &str) -> AppResult<PathBuf> {
        let root = normalize_lexical(&if self.tmp_dir.is_absolute() {
            self.tmp_dir.clone()
        } else {
            std::env::current_dir()?.join(&self.tmp_dir)
        });
        let candidate = Path::new(file_path);
        let target = normalize_lexical(&if candidate.is_absolute() {
            candidate.to_path_buf()
        } else {
            root.join(candidate)
        });
        if !target.starts_with(&root) {
            return Err(AppError::generic(format!(
                "Refusing to access path outside tmp dir: {}",
                target.display()
            )));
        }
        // Also check canonical path if both exist to prevent symlink escape
        if let (Ok(canon_root), Ok(canon_target)) =
            (std::fs::canonicalize(&root), std::fs::canonicalize(&target))
        {
            if !canon_target.starts_with(&canon_root) {
                return Err(AppError::generic(format!(
                    "Refusing to access path outside tmp dir: {}",
                    target.display()
                )));
            }
        }
        Ok(target)
    }
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}
