use serde_json::{Map, Value, json};
use std::fmt;

#[derive(Debug, Clone)]
pub enum AppError {
    Cli {
        message: String,
        details: Option<Value>,
        exit_code: i32,
    },
    JiraApi {
        message: String,
        status_code: u16,
        body: Option<Value>,
    },
    Generic {
        name: String,
        message: String,
    },
}

impl AppError {
    pub fn cli(message: impl Into<String>, details: Value) -> Self {
        Self::Cli {
            message: message.into(),
            details: Some(details),
            exit_code: 1,
        }
    }

    pub fn cli_code(message: impl Into<String>, code: &str) -> Self {
        Self::Cli {
            message: message.into(),
            details: Some(json!({ "code": code })),
            exit_code: 1,
        }
    }

    pub fn jira_api(message: impl Into<String>, status_code: u16, body: Option<Value>) -> Self {
        Self::JiraApi {
            message: message.into(),
            status_code,
            body,
        }
    }

    pub fn generic(message: impl Into<String>) -> Self {
        Self::Generic {
            name: "Error".to_string(),
            message: message.into(),
        }
    }

    pub fn exit_code(&self) -> i32 {
        match self {
            Self::Cli { exit_code, .. } => *exit_code,
            _ => 1,
        }
    }

    pub fn status_code(&self) -> Option<u16> {
        match self {
            Self::JiraApi { status_code, .. } => Some(*status_code),
            _ => None,
        }
    }

    pub fn error_name(&self) -> &str {
        match self {
            Self::Cli { .. } => "CliError",
            Self::JiraApi { .. } => "JiraApiError",
            Self::Generic { name, .. } => name.as_str(),
        }
    }

    pub fn details(&self) -> Option<&Value> {
        match self {
            Self::Cli { details, .. } => details.as_ref(),
            _ => None,
        }
    }

    pub fn to_error_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("ok".to_string(), Value::Bool(false));
        obj.insert("error".to_string(), Value::String(self.error_name().to_string()));
        obj.insert("message".to_string(), Value::String(self.to_string()));
        if let Some(details) = self.details() {
            obj.insert("details".to_string(), details.clone());
        }
        if let Some(code) = self.status_code() {
            obj.insert("statusCode".to_string(), Value::Number(code.into()));
        }
        Value::Object(obj)
    }
}

impl fmt::Display for AppError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cli { message, .. }
            | Self::JiraApi { message, .. }
            | Self::Generic { message, .. } => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for AppError {}

impl From<std::io::Error> for AppError {
    fn from(err: std::io::Error) -> Self {
        Self::generic(err.to_string())
    }
}

impl From<serde_json::Error> for AppError {
    fn from(err: serde_json::Error) -> Self {
        Self::generic(err.to_string())
    }
}

impl From<rusqlite::Error> for AppError {
    fn from(err: rusqlite::Error) -> Self {
        Self::generic(format!("Database error: {err}"))
    }
}

pub type AppResult<T> = Result<T, AppError>;
