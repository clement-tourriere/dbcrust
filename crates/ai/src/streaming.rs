//! Stream AI responses to terminal via mpsc channel

use crate::{AiError, AiStreamEvent};
use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::mpsc;

/// Stream AI response to terminal, collecting the full text.
/// Uses dim ANSI coloring for AI output.
/// Respects interrupt flag (Ctrl-C cancels mid-stream).
pub async fn stream_to_terminal(
    mut rx: mpsc::Receiver<AiStreamEvent>,
    interrupt_flag: &Arc<AtomicBool>,
) -> Result<String, AiError> {
    let mut full_response = String::new();
    // Not `stdout().lock()`: a lock held across the awaits below blocks every
    // other writer for the whole response, and the console `tracing` layer
    // writes to stdout from the request task. genai's error event (see
    // `dbcrust::log_filter`, which switches that target off) and, at debug or
    // trace level, reqwest's and hyper's connection events then waited for a
    // lock that is only released when the request finishes — which it never
    // does, as it is stuck on that event: `??` hung on a failed request.
    // `Stdout` locks per write.
    let mut handle = std::io::stdout();

    // Start dim coloring
    let _ = write!(handle, "\x1b[2m");
    let _ = handle.flush();

    loop {
        // Check for interrupt. Returning Err (never the partial text!) is
        // essential: a truncated UPDATE/DELETE offered for execution would
        // be worse than no SQL at all.
        if interrupt_flag.load(Ordering::Relaxed) {
            let _ = writeln!(handle, "\x1b[0m");
            let _ = handle.flush();
            return Err(AiError::Cancelled);
        }

        // The periodic tick re-checks the flag even when the provider has
        // stalled and no events arrive
        let event = tokio::select! {
            event = rx.recv() => event,
            _ = tokio::time::sleep(std::time::Duration::from_millis(100)) => continue,
        };

        match event {
            Some(AiStreamEvent::TextDelta(text)) => {
                full_response.push_str(&text);
                let _ = write!(handle, "{text}");
                let _ = handle.flush();
            }
            Some(AiStreamEvent::Done) => {
                break;
            }
            Some(AiStreamEvent::Error(msg)) => {
                let _ = write!(handle, "\x1b[0m");
                let _ = handle.flush();
                return Err(AiError::RequestFailed(msg));
            }
            None => {
                // Channel closed
                break;
            }
        }
    }

    // Reset coloring
    let _ = writeln!(handle, "\x1b[0m");
    let _ = handle.flush();

    Ok(full_response)
}

/// Extract SQL from AI response, stripping markdown fences if present
pub fn extract_sql(response: &str) -> String {
    let trimmed = response.trim();

    // Strip markdown code fences. Any fence language tag counts (```sql,
    // ```postgresql, ```mysql, …) — keeping the fence line guaranteed a
    // syntax error on execution.
    if trimmed.starts_with("```") {
        let lines: Vec<&str> = trimmed.lines().collect();
        if lines.len() >= 2 {
            let start = 1;
            let end = if lines.last().is_some_and(|l| l.trim() == "```") {
                lines.len() - 1
            } else {
                lines.len()
            };
            return lines[start..end].join("\n").trim().to_string();
        }
    }

    trimmed.to_string()
}

/// Check if SQL is likely a read-only query, used to decide whether
/// AI-generated SQL may run without confirmation. The classification logic
/// lives in [`dbcrust_core::safety`], shared with the CLI `--read-only` guard.
pub use dbcrust_core::safety::is_read_only_sql as is_select_query;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_sql_plain() {
        let sql = "SELECT * FROM users LIMIT 100;";
        assert_eq!(extract_sql(sql), sql);
    }

    #[test]
    fn test_extract_sql_with_fences() {
        let response = "```sql\nSELECT * FROM users LIMIT 100;\n```";
        assert_eq!(extract_sql(response), "SELECT * FROM users LIMIT 100;");
    }

    #[test]
    fn test_extract_sql_with_plain_fences() {
        let response = "```\nSELECT * FROM users;\n```";
        assert_eq!(extract_sql(response), "SELECT * FROM users;");
    }

    #[test]
    fn test_extract_sql_strips_any_fence_tag() {
        assert_eq!(extract_sql("```postgresql\nSELECT 1;\n```"), "SELECT 1;");
        assert_eq!(extract_sql("```mysql\nSELECT 1;\n```"), "SELECT 1;");
    }
}
