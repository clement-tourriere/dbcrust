//! The `tracing` filter strings DBCrust installs, in one place.
//!
//! **The `genai` target is always off**, whatever level or filter string the
//! user configures. genai logs the raw error itself before DBCrust sees it —
//! `tracing::error!("Error: {err}")` in its stream adapters carries the full
//! request URL (an endpoint's userinfo, path and query included), `genai::webc`
//! logs response bodies at TRACE and the Anthropic adapter raw frames at WARN —
//! so the cleaned text of `dbcrust_ai::provider_text` would be printed right
//! under the secret it removed. (A genai error event printed by the console
//! layer also used to hang a failed `??`: the stream held the stdout lock while
//! the event, written from the request task, waited for it. The stream no
//! longer holds it, see `dbcrust_ai::streaming`.)
//!
//! Anything that installs its own subscriber must do the same:
//! [`silence_genai`] turns any directive list into one that does.

use crate::config::LogLevel;

/// `directives` (an `EnvFilter` string such as `info,sqlx=off`) with every
/// directive about `genai` or one of its modules dropped and `genai=off`
/// appended: a user's `trace`, `genai=debug` or
/// `genai::adapter::adapters::openai::streamer=error` cannot bring it back.
pub fn silence_genai(directives: &str) -> String {
    let mut kept: Vec<&str> = directives
        .split(',')
        .map(str::trim)
        .filter(|d| !d.is_empty() && !is_genai_directive(d))
        .collect();
    kept.push("genai=off");
    kept.join(",")
}

fn is_genai_directive(directive: &str) -> bool {
    let target = directive.split('=').next().unwrap_or(directive).trim();
    target == "genai" || target.starts_with("genai::")
}

/// The filter of the `dbcrust` binary for the configured level. At the default
/// level the AWS SDK crates (opt-in `aws`/`s3` features), which narrate every
/// credential resolution at INFO, only speak up for warnings.
pub fn cli_directives(level: LogLevel) -> String {
    let directives = match level {
        LogLevel::Trace => "trace",
        LogLevel::Debug => "debug",
        LogLevel::Info => "info,aws_config=warn,aws_runtime=warn,aws_smithy_runtime=warn",
        LogLevel::Warn => "warn",
        LogLevel::Error => "error",
    };
    silence_genai(directives)
}

/// The filter of `dbcrust broker`: `RUST_LOG` if it is set, else `info` with
/// sqlx's statement logging off (slow-statement warnings carry the SQL).
pub fn broker_directives(rust_log: Option<&str>) -> String {
    let user = rust_log.filter(|d| !d.trim().is_empty());
    silence_genai(user.unwrap_or("info,sqlx=off"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;
    use std::sync::{Arc, Mutex};
    use tracing_subscriber::{EnvFilter, fmt, layer::SubscriberExt};

    #[rstest]
    #[case("info", "info,genai=off")]
    #[case("", "genai=off")]
    #[case(" trace , sqlx=off ", "trace,sqlx=off,genai=off")]
    #[case("genai=trace", "genai=off")]
    #[case("info,genai=debug,sqlx=off", "info,sqlx=off,genai=off")]
    #[case("genai", "genai=off")]
    #[case("debug,genai::webc=trace", "debug,genai=off")]
    #[case(
        "genai::adapter::adapters::openai::streamer=error,warn",
        "warn,genai=off"
    )]
    // a target that only starts with the same letters is somebody else's
    #[case(
        "genai_extra=info,generic=warn",
        "genai_extra=info,generic=warn,genai=off"
    )]
    fn genai_is_replaced_by_off(#[case] directives: &str, #[case] expected: &str) {
        assert_eq!(silence_genai(directives), expected);
    }

    #[rstest]
    #[case(LogLevel::Trace, "trace,genai=off")]
    #[case(LogLevel::Debug, "debug,genai=off")]
    #[case(
        LogLevel::Info,
        "info,aws_config=warn,aws_runtime=warn,aws_smithy_runtime=warn,genai=off"
    )]
    #[case(LogLevel::Warn, "warn,genai=off")]
    #[case(LogLevel::Error, "error,genai=off")]
    fn the_cli_filter_per_level(#[case] level: LogLevel, #[case] expected: &str) {
        assert_eq!(cli_directives(level), expected);
    }

    #[rstest]
    #[case(None, "info,sqlx=off,genai=off")]
    #[case(Some(" "), "info,sqlx=off,genai=off")]
    #[case(Some("trace"), "trace,genai=off")]
    #[case(Some("debug,genai=trace"), "debug,genai=off")]
    fn the_broker_filter(#[case] rust_log: Option<&str>, #[case] expected: &str) {
        assert_eq!(broker_directives(rust_log), expected);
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
        // custom filter strings that name genai, as RUST_LOG could
        for custom in [
            "trace",
            "genai=trace",
            "info,genai::adapter=trace",
            "genai::adapter::adapters::openai::streamer=error",
        ] {
            let logged = logged_with(&broker_directives(Some(custom)));
            assert!(!logged.contains("GENAI"), "{custom}: {logged}");
        }
        // the filter is not simply off: the other targets are unaffected
        assert!(logged_with(&cli_directives(LogLevel::Trace)).contains("OURS-TRACE"));
        // and without the silencing the same events do come through
        assert!(logged_with("trace").contains("GENAI-ERROR"));
    }
}
