//! The `tracing` filter of the `dbcrust` binary, built from the configured level.
//!
//! **The `genai` target is always off.** genai logs its raw error itself before
//! DBCrust sees it (`tracing::error!("Error: {err}")` in its stream adapters
//! carries the request URL, an endpoint's userinfo and query included; response
//! bodies at TRACE, raw frames at WARN), which would print what
//! `dbcrust_ai::provider_text` keeps out of the error. A program that embeds
//! `dbcrust-ai` and installs its own subscriber should add `genai=off` too.
//!
//! **The HTTP and TLS stack stops at INFO.** `hyper_util`'s connector and
//! `reqwest` log the host they dial at DEBUG, and `rustls` the server name on
//! a session-cache miss; the URL parser can promote part of a malformed AI
//! endpoint (`https:///SECRET/v1`) to that host. Capping them at INFO (only
//! needed at the DEBUG and TRACE levels) keeps their warnings.

use crate::config::LogLevel;

/// Targets that log a dialed host or server name below INFO.
const CONNECTION_TARGETS: &str = "hyper_util=info,reqwest=info,rustls=info";

/// sqlx logs every statement slower than 1 s at WARN under this target, with
/// the SQL text (and so any literal in it). Off unless the user asks for DEBUG
/// or TRACE: a default run must not repeat the statement into a log.
const STATEMENT_TEXT_TARGET: &str = "sqlx::query";

/// The `fmt` layer for the console: **standard error**, never standard output,
/// which belongs to the results (`-o json|jsonl|csv` must stay parseable, and
/// a completion reply must be alone on it).
pub fn console_layer<S>() -> impl tracing_subscriber::Layer<S>
where
    S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
{
    tracing_subscriber::fmt::layer()
        .compact()
        .with_writer(std::io::stderr)
}

/// The filter string for the configured level, with `genai=off` last. At the
/// default level the AWS SDK crates (opt-in `aws`/`s3` features), which narrate
/// every credential resolution at INFO, only speak up for warnings.
pub fn cli_directives(level: LogLevel) -> String {
    let directives = match level {
        LogLevel::Trace => format!("trace,{CONNECTION_TARGETS}"),
        LogLevel::Debug => format!("debug,{CONNECTION_TARGETS}"),
        LogLevel::Info => format!(
            "info,aws_config=warn,aws_runtime=warn,aws_smithy_runtime=warn,{STATEMENT_TEXT_TARGET}=off"
        ),
        LogLevel::Warn => format!("warn,{STATEMENT_TEXT_TARGET}=off"),
        LogLevel::Error => format!("error,{STATEMENT_TEXT_TARGET}=off"),
    };
    format!("{directives},genai=off")
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;
    use std::sync::{Arc, Mutex};
    use tracing_subscriber::{EnvFilter, fmt, layer::SubscriberExt, util::SubscriberInitExt};

    #[rstest]
    #[case(
        LogLevel::Trace,
        "trace,hyper_util=info,reqwest=info,rustls=info,genai=off"
    )]
    #[case(
        LogLevel::Debug,
        "debug,hyper_util=info,reqwest=info,rustls=info,genai=off"
    )]
    #[case(
        LogLevel::Info,
        "info,aws_config=warn,aws_runtime=warn,aws_smithy_runtime=warn,sqlx::query=off,genai=off"
    )]
    #[case(LogLevel::Warn, "warn,sqlx::query=off,genai=off")]
    #[case(LogLevel::Error, "error,sqlx::query=off,genai=off")]
    fn the_cli_filter_per_level(#[case] level: LogLevel, #[case] expected: &str) {
        assert_eq!(cli_directives(level), expected);
    }

    #[derive(Clone, Default)]
    struct Buffer(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Buffer {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> fmt::MakeWriter<'a> for Buffer {
        type Writer = Buffer;
        fn make_writer(&'a self) -> Buffer {
            self.clone()
        }
    }

    /// What an `EnvFilter` built from `directives` lets through, from genai's
    /// real targets and one of ours, at every level.
    fn logged_with(directives: &str) -> String {
        let buffer = Buffer::default();
        let subscriber = tracing_subscriber::registry()
            .with(EnvFilter::new(directives))
            .with(fmt::layer().with_writer(buffer.clone()).with_ansi(false));
        tracing::subscriber::with_default(subscriber, || {
            tracing::error!(target: "genai::adapter::adapters::openai::streamer", "GENAI-ERROR url=http://h/FIXTUREPATH?key=FIXTUREKEY");
            tracing::warn!(target: "genai::adapter::adapters::anthropic::streamer", "GENAI-WARN raw frame");
            tracing::debug!(target: "genai::webc::web_stream", "GENAI-DEBUG");
            tracing::trace!(target: "genai::webc::web_client", "GENAI-TRACE body");
            tracing::trace!(target: "dbcrust_ai", "OURS-TRACE");
            tracing::debug!(target: "reqwest::connect", "HOST-DEBUG starting new connection");
            tracing::debug!(target: "hyper_util::client::legacy::connect::http", "HOST-DEBUG connecting");
            tracing::debug!(target: "rustls::client::hs", "HOST-DEBUG no cached session");
            tracing::trace!(target: "hyper_util::client::legacy::connect::http", "HOST-TRACE resolving host");
            tracing::warn!(target: "rustls::client::hs", "TLS-WARN kept");
        });
        let bytes = buffer.0.lock().unwrap().clone();
        String::from_utf8(bytes).unwrap()
    }

    #[test]
    fn genai_events_are_dropped_at_every_level_and_ours_are_kept() {
        for level in [
            LogLevel::Trace,
            LogLevel::Debug,
            LogLevel::Info,
            LogLevel::Warn,
            LogLevel::Error,
        ] {
            let logged = logged_with(&cli_directives(level));
            assert!(
                !logged.contains("GENAI") && !logged.contains("FIXTURE"),
                "{level:?}: {logged}"
            );
        }
        // the filter is not simply off: the other targets are unaffected
        assert!(logged_with(&cli_directives(LogLevel::Trace)).contains("OURS-TRACE"));
        // the connection stack never names a host, but keeps its warnings
        for level in [LogLevel::Trace, LogLevel::Debug] {
            let logged = logged_with(&cli_directives(level));
            assert!(!logged.contains("HOST-"), "{level:?}: {logged}");
            assert!(logged.contains("TLS-WARN"), "{level:?}: {logged}");
        }
        // and without the silencing the same events do come through
        assert!(logged_with("trace").contains("GENAI-ERROR"));
    }

    /// sqlx's "slow statement" warning repeats the SQL text: silent at the
    /// default levels, available when the user asks for debug output.
    #[test]
    fn the_slow_statement_warning_with_the_sql_text_is_off_by_default() {
        let slow = |directives: &str| {
            let buffer = Buffer::default();
            let subscriber = tracing_subscriber::registry()
                .with(EnvFilter::new(directives))
                .with(fmt::layer().with_writer(buffer.clone()).with_ansi(false));
            tracing::subscriber::with_default(subscriber, || {
                tracing::warn!(target: "sqlx::query", "slow statement: db.statement=\"SELECT 'secret'\"");
                tracing::warn!(target: "sqlx::pool::acquire", "POOL-WARN kept");
            });
            let bytes = buffer.0.lock().unwrap().clone();
            String::from_utf8(bytes).unwrap()
        };
        for level in [LogLevel::Info, LogLevel::Warn, LogLevel::Error] {
            let logged = slow(&cli_directives(level));
            assert!(!logged.contains("secret"), "{level:?}: {logged}");
        }
        assert!(slow(&cli_directives(LogLevel::Warn)).contains("POOL-WARN"));
        assert!(slow(&cli_directives(LogLevel::Debug)).contains("secret"));
    }

    const CHILD_FLAG: &str = "DBCRUST_LOG_FILTER_CHILD";

    /// The child half of the test below: only does anything when the parent
    /// sets the flag, then logs one line through the console layer.
    #[test]
    fn console_layer_child() {
        if std::env::var_os(CHILD_FLAG).is_none() {
            return;
        }
        tracing_subscriber::registry().with(console_layer()).init();
        tracing::warn!("CONSOLE-LINE-MARKER");
    }

    /// The console layer writes to standard error, never standard output: a
    /// real subprocess logs one line and the two streams are inspected.
    #[test]
    fn the_console_layer_writes_to_stderr_and_not_to_stdout() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "log_filter::tests::console_layer_child",
                "--exact",
                "--nocapture",
            ])
            .env(CHILD_FLAG, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stdout}{stderr}");
        assert!(stderr.contains("CONSOLE-LINE-MARKER"), "stderr: {stderr}");
        assert!(!stdout.contains("CONSOLE-LINE-MARKER"), "stdout: {stdout}");
    }
}
