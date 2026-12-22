use jira_cli::cli::run_cli;
use std::io::Write;

#[tokio::main]
async fn main() {
    if let Err(err) = run_cli().await {
        let body = err.to_error_json();
        let text = serde_json::to_string_pretty(&body)
            .unwrap_or_else(|_| format!(r#"{{"ok":false,"error":"Error","message":"{err}"}}"#));
        let mut stderr = std::io::stderr().lock();
        let _ = writeln!(stderr, "{text}");
        std::process::exit(err.exit_code());
    }
}
