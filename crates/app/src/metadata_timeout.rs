//! A time limit for catalog reads.
//!
//! `metadata_timeout_seconds` bounds every single metadata request (schemas,
//! tables, columns, functions, table details, …) the app layer makes through
//! [`TimedMetadata`]. Completion, which runs while the user types, uses the
//! configured value; what the user asked for explicitly (`\d`, `\dt`, the
//! schema browser, the desktop app) uses `max(configured, 60 s)`
//! ([`explicit_metadata_timeout`]). It is **per request**: a traversal of a
//! whole schema is many requests, each with its own budget; query execution,
//! connecting and waiting for the connection mutex are not metadata requests
//! and are not covered.
//!
//! When the limit expires the pending future is dropped, which ends the
//! client's wait. Whether the server notices and stops its own work is up to
//! the driver; nothing here promises it.
//!
//! The setting is read when a `Database` is created, so a changed value
//! applies to the next connection.

use std::future::Future;
use std::time::Duration;

use async_trait::async_trait;
use dbcrust_core::database::{DatabaseError, MetadataProvider};
use dbcrust_core::model::TableDetails;
use std::collections::HashMap;

/// Default of `metadata_timeout_seconds`.
pub const DEFAULT_METADATA_TIMEOUT_SECONDS: u64 = 10;
/// Largest accepted `metadata_timeout_seconds` (one day, the `\config` limit).
pub const MAX_METADATA_TIMEOUT_SECONDS: u64 = 86_400;

/// The limit a configured value stands for. `0` and anything above one day
/// (only reachable by editing the TOML by hand; `\config set` refuses them)
/// fall back to the default instead of disabling or stretching the limit.
pub fn effective_metadata_timeout(seconds: u64) -> Duration {
    if (1..=MAX_METADATA_TIMEOUT_SECONDS).contains(&seconds) {
        Duration::from_secs(seconds)
    } else {
        Duration::from_secs(DEFAULT_METADATA_TIMEOUT_SECONDS)
    }
}

/// The floor of the limit for what the user asked for explicitly (`\d`,
/// `\dt`, the schema browser, the desktop app's schema loading). Existing
/// config files carry `metadata_timeout_seconds = 10`, written before the
/// setting did anything, and a catalog that is slow but works must keep
/// working there; only completion, which runs while the user types, uses the
/// configured value as it is.
pub const EXPLICIT_METADATA_TIMEOUT_SECONDS: u64 = 60;

/// The limit for explicit requests: `max(configured, 60 s)`, with the same
/// fallback for handwritten values as [`effective_metadata_timeout`].
pub fn explicit_metadata_timeout(configured_seconds: u64) -> Duration {
    effective_metadata_timeout(configured_seconds)
        .max(Duration::from_secs(EXPLICIT_METADATA_TIMEOUT_SECONDS))
}

/// Whether `error` is the one [`TimedMetadata`] gives when a request ran out of
/// time (as opposed to the provider's own failure).
pub fn is_timeout_error(error: &(dyn std::error::Error + 'static)) -> bool {
    matches!(
        error.downcast_ref::<DatabaseError>(),
        Some(DatabaseError::QueryError(message))
            if message.starts_with(TIMEOUT_MESSAGE_START) && message.contains("timed out after")
    )
}

const TIMEOUT_MESSAGE_START: &str = "Metadata request '";

/// Why a bounded request failed, kept apart so a caller that would retry with
/// another spelling of a name does not retry a request that already ran out of
/// time.
#[derive(Debug)]
pub(crate) enum Bounded {
    TimedOut(DatabaseError),
    Failed(DatabaseError),
}

impl Bounded {
    pub(crate) fn timed_out(&self) -> bool {
        matches!(self, Bounded::TimedOut(_))
    }

    pub(crate) fn into_error(self) -> DatabaseError {
        match self {
            Bounded::TimedOut(error) | Bounded::Failed(error) => error,
        }
    }
}

/// A [`MetadataProvider`] that gives every request at most `limit`.
///
/// Borrows the provider, so building one is free and bulk readers can share
/// one by reference across their concurrent futures.
pub struct TimedMetadata<'a> {
    inner: &'a dyn MetadataProvider,
    limit: Duration,
}

impl<'a> TimedMetadata<'a> {
    pub fn new(inner: &'a dyn MetadataProvider, limit: Duration) -> Self {
        Self { inner, limit }
    }

    /// The per-request limit.
    pub fn limit(&self) -> Duration {
        self.limit
    }

    async fn bounded<T>(
        &self,
        operation: &'static str,
        request: impl Future<Output = Result<T, DatabaseError>>,
    ) -> Result<T, Bounded> {
        match tokio::time::timeout(self.limit, request).await {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(error)) => Err(Bounded::Failed(error)),
            // Operation and limit only: no SQL, names or credentials
            Err(_) => Err(Bounded::TimedOut(DatabaseError::QueryError(format!(
                "{TIMEOUT_MESSAGE_START}{operation}' timed out after {} seconds \
                 (metadata_timeout_seconds)",
                self.limit.as_secs_f64()
            )))),
        }
    }

    pub(crate) async fn table_details_bounded(
        &self,
        table: &str,
        schema: Option<&str>,
    ) -> Result<TableDetails, Bounded> {
        self.bounded(
            "get_table_details",
            self.inner.get_table_details(table, schema),
        )
        .await
    }

    pub(crate) async fn columns_bounded(
        &self,
        table: &str,
        schema: Option<&str>,
    ) -> Result<Vec<String>, Bounded> {
        self.bounded("get_columns", self.inner.get_columns(table, schema))
            .await
    }
}

#[async_trait]
impl MetadataProvider for TimedMetadata<'_> {
    async fn get_schemas(&self) -> Result<Vec<String>, DatabaseError> {
        self.bounded("get_schemas", self.inner.get_schemas())
            .await
            .map_err(Bounded::into_error)
    }

    async fn get_tables(&self, schema: Option<&str>) -> Result<Vec<String>, DatabaseError> {
        self.bounded("get_tables", self.inner.get_tables(schema))
            .await
            .map_err(Bounded::into_error)
    }

    async fn get_columns(
        &self,
        table: &str,
        schema: Option<&str>,
    ) -> Result<Vec<String>, DatabaseError> {
        self.columns_bounded(table, schema)
            .await
            .map_err(Bounded::into_error)
    }

    async fn get_functions(&self, schema: Option<&str>) -> Result<Vec<String>, DatabaseError> {
        self.bounded("get_functions", self.inner.get_functions(schema))
            .await
            .map_err(Bounded::into_error)
    }

    async fn get_table_details(
        &self,
        table: &str,
        schema: Option<&str>,
    ) -> Result<TableDetails, DatabaseError> {
        self.table_details_bounded(table, schema)
            .await
            .map_err(Bounded::into_error)
    }

    async fn get_search_qualifiers(&self) -> Result<Vec<String>, DatabaseError> {
        self.bounded("get_search_qualifiers", self.inner.get_search_qualifiers())
            .await
            .map_err(Bounded::into_error)
    }

    async fn get_table_kinds(
        &self,
        names: &[String],
    ) -> Result<HashMap<String, String>, DatabaseError> {
        self.bounded("get_table_kinds", self.inner.get_table_kinds(names))
            .await
            .map_err(Bounded::into_error)
    }

    fn supports_explain(&self) -> bool {
        self.inner.supports_explain()
    }

    fn default_schema(&self) -> Option<String> {
        self.inner.default_schema()
    }
}

/// A fake provider/client shared by this module's tests and `db.rs`'s.
#[cfg(any(test, feature = "test-support"))]
pub mod testing {
    use super::*;
    use dbcrust_core::database::{
        ConnectionInfo, DatabaseClient, DatabaseType, ServerInfo, StructuredQueryResult,
    };
    use dbcrust_core::model::ColumnInfo;
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Counts how many pending requests were dropped (= abandoned) so far.
    #[derive(Default, Clone)]
    pub struct DropCount(pub Arc<AtomicUsize>);

    struct DropMarker(Arc<AtomicUsize>);
    impl Drop for DropMarker {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// Never answers `stall` requests; answers the rest at once.
    #[derive(Clone, Default)]
    pub struct FakeMeta {
        /// Every request seen, as `operation:schema.table`
        pub calls: Arc<Mutex<Vec<String>>>,
        /// Table names (or `*` for every request) that never answer
        pub stall: Vec<&'static str>,
        pub dropped: DropCount,
        /// An error every request answers with, untouched
        pub fail_with: Option<String>,
        /// A slow but working catalog: every request answers after this long
        pub delay: Option<Duration>,
        /// Tables whose column lookup answers with no columns at all
        pub empty: Vec<&'static str>,
    }

    impl FakeMeta {
        pub fn stalling(names: &[&'static str]) -> Self {
            Self {
                stall: names.to_vec(),
                ..Self::default()
            }
        }

        pub fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }

        async fn enter(
            &self,
            operation: &str,
            schema: Option<&str>,
            table: &str,
        ) -> Result<(), DatabaseError> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("{operation}:{}.{table}", schema.unwrap_or("-")));
            if let Some(message) = &self.fail_with {
                return Err(DatabaseError::MetadataError(message.clone()));
            }
            if let Some(delay) = self.delay {
                tokio::time::sleep(delay).await;
            }
            if self.stall.iter().any(|s| *s == "*" || *s == table) {
                let _marker = DropMarker(self.dropped.0.clone());
                std::future::pending::<()>().await;
            }
            Ok(())
        }
    }

    pub fn details(name: &str, columns: usize) -> TableDetails {
        TableDetails {
            name: name.to_string(),
            schema: "public".to_string(),
            full_name: format!("public.{name}"),
            columns: (0..columns)
                .map(|i| ColumnInfo {
                    name: format!("c{i}"),
                    data_type: "text".to_string(),
                    collation: String::new(),
                    nullable: true,
                    default_value: None,
                    enum_values: None,
                })
                .collect(),
            indexes: vec![],
            check_constraints: vec![],
            foreign_keys: vec![],
            referenced_by: vec![],
            nested_field_details: HashMap::new(),
        }
    }

    #[async_trait]
    impl MetadataProvider for FakeMeta {
        async fn get_schemas(&self) -> Result<Vec<String>, DatabaseError> {
            self.enter("schemas", None, "").await?;
            Ok(vec!["public".into()])
        }

        async fn get_tables(&self, schema: Option<&str>) -> Result<Vec<String>, DatabaseError> {
            self.enter("tables", schema, "").await?;
            Ok(vec!["orders".into()])
        }

        async fn get_columns(
            &self,
            table: &str,
            schema: Option<&str>,
        ) -> Result<Vec<String>, DatabaseError> {
            self.enter("columns", schema, table).await?;
            if self.empty.contains(&table) {
                return Ok(vec![]);
            }
            // `dotted.name` only exists verbatim, in the default schema
            Ok(match (schema, table) {
                (Some(_), "name") => vec![],
                _ => vec!["id".into()],
            })
        }

        async fn get_functions(&self, schema: Option<&str>) -> Result<Vec<String>, DatabaseError> {
            self.enter("functions", schema, "").await?;
            Ok(vec!["now".into()])
        }

        async fn get_table_details(
            &self,
            table: &str,
            schema: Option<&str>,
        ) -> Result<TableDetails, DatabaseError> {
            self.enter("details", schema, table).await?;
            Ok(match (schema, table) {
                (Some(_), "name") => details(table, 0),
                _ => details(table, 1),
            })
        }

        async fn get_search_qualifiers(&self) -> Result<Vec<String>, DatabaseError> {
            self.enter("qualifiers", None, "").await?;
            Ok(vec!["title".into()])
        }

        async fn get_table_kinds(
            &self,
            names: &[String],
        ) -> Result<HashMap<String, String>, DatabaseError> {
            self.enter("kinds", None, "").await?;
            Ok(names
                .iter()
                .map(|n| (n.clone(), "hash".to_string()))
                .collect())
        }

        fn supports_explain(&self) -> bool {
            true
        }

        fn default_schema(&self) -> Option<String> {
            Some("public".into())
        }
    }

    /// A `DatabaseClient` over [`FakeMeta`]; queries answer at once.
    pub struct FakeClient {
        pub meta: FakeMeta,
        info: ConnectionInfo,
        /// Rows every query answers with
        rows: usize,
    }

    impl FakeClient {
        pub fn new(meta: FakeMeta) -> Self {
            Self {
                meta,
                info: ConnectionInfo {
                    database_type: DatabaseType::PostgreSQL,
                    ..ConnectionInfo::default()
                },
                rows: 1,
            }
        }

        /// An Oracle client whose queries answer with `rows` rows.
        pub fn oracle(meta: FakeMeta, rows: usize) -> Self {
            let mut client = Self::new(meta);
            client.info.database_type = DatabaseType::Oracle;
            client.rows = rows;
            client
        }
    }

    #[async_trait]
    impl DatabaseClient for FakeClient {
        async fn execute_query_structured(
            &self,
            _sql: &str,
        ) -> Result<StructuredQueryResult, DatabaseError> {
            let mut table = vec![vec!["one".into()]];
            table.extend((0..self.rows).map(|_| vec!["1".into()]));
            Ok(StructuredQueryResult::from_display_rows(table))
        }
        async fn test_query(&self, _sql: &str) -> Result<(), DatabaseError> {
            Ok(())
        }
        async fn explain_query(&self, _sql: &str) -> Result<Vec<Vec<String>>, DatabaseError> {
            Ok(vec![])
        }
        async fn explain_query_raw(&self, _sql: &str) -> Result<Vec<Vec<String>>, DatabaseError> {
            Ok(vec![])
        }
        async fn list_databases(&self) -> Result<Vec<Vec<String>>, DatabaseError> {
            Ok(vec![])
        }
        async fn connect_to_database(&mut self, _database: &str) -> Result<(), DatabaseError> {
            Ok(())
        }
        fn get_current_database(&self) -> String {
            "fake".into()
        }
        fn get_connection_info(&self) -> &ConnectionInfo {
            &self.info
        }
        fn get_metadata_provider(&self) -> &dyn MetadataProvider {
            &self.meta
        }
        async fn is_connected(&self) -> bool {
            true
        }
        async fn close(&mut self) -> Result<(), DatabaseError> {
            Ok(())
        }
        async fn get_server_info(&self) -> Result<ServerInfo, DatabaseError> {
            Err(DatabaseError::ConnectionError("fake".into()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;
    use rstest::rstest;
    use std::sync::atomic::Ordering;

    /// A generous ceiling so a broken limit fails the test instead of hanging it.
    const OUTER: Duration = Duration::from_secs(10);
    const LIMIT: Duration = Duration::from_millis(60);

    async fn within_outer<T>(future: impl Future<Output = T>) -> T {
        tokio::time::timeout(OUTER, future)
            .await
            .expect("the metadata limit did not stop a stalled request")
    }

    #[rstest]
    #[case(0, 10)]
    #[case(1, 1)]
    #[case(10, 10)]
    #[case(86_400, 86_400)]
    #[case(86_401, 10)]
    #[case(u64::MAX, 10)]
    fn handwritten_values_outside_the_range_fall_back_to_the_default(
        #[case] configured: u64,
        #[case] seconds: u64,
    ) {
        assert_eq!(
            effective_metadata_timeout(configured),
            Duration::from_secs(seconds)
        );
    }

    #[rstest]
    #[case(10, 60)] // the value existing config files carry
    #[case(1, 60)]
    #[case(60, 60)]
    #[case(120, 120)]
    #[case(86_400, 86_400)]
    #[case(0, 60)] // handwritten: default 10, then the floor
    #[case(90_000, 60)]
    fn explicit_requests_get_at_least_a_minute(#[case] configured: u64, #[case] seconds: u64) {
        assert_eq!(
            explicit_metadata_timeout(configured),
            Duration::from_secs(seconds)
        );
    }

    #[test]
    fn legacy_toml_gets_the_default_and_a_custom_value_is_kept() {
        let legacy: crate::config::Config = toml::from_str("default_limit = 5\n").unwrap();
        assert_eq!(legacy.metadata_timeout_seconds, 10);
        let custom: crate::config::Config =
            toml::from_str("metadata_timeout_seconds = 3\n").unwrap();
        assert_eq!(custom.metadata_timeout_seconds, 3);
        assert_eq!(
            effective_metadata_timeout(custom.metadata_timeout_seconds),
            Duration::from_secs(3)
        );
    }

    #[tokio::test]
    async fn fast_requests_and_provider_errors_pass_through_untouched() {
        let meta = FakeMeta::default();
        let timed = TimedMetadata::new(&meta, LIMIT);
        assert_eq!(timed.get_schemas().await.unwrap(), ["public"]);
        assert_eq!(timed.get_tables(Some("s")).await.unwrap(), ["orders"]);
        assert_eq!(timed.get_columns("t", None).await.unwrap(), ["id"]);
        assert_eq!(timed.get_functions(None).await.unwrap(), ["now"]);
        assert_eq!(
            timed
                .get_table_details("t", None)
                .await
                .unwrap()
                .columns
                .len(),
            1
        );

        let failing = FakeMeta {
            fail_with: Some("catalog exploded".into()),
            ..FakeMeta::default()
        };
        let timed = TimedMetadata::new(&failing, LIMIT);
        let error = timed.get_tables(None).await.unwrap_err();
        // The provider's own error, not a timeout
        assert!(matches!(error, DatabaseError::MetadataError(ref m) if m == "catalog exploded"));
    }

    #[tokio::test]
    async fn a_stalled_request_ends_with_an_error_and_is_dropped() {
        let meta = FakeMeta::stalling(&["*"]);
        let timed = TimedMetadata::new(&meta, LIMIT);

        let started = std::time::Instant::now();
        let error = within_outer(timed.get_tables(None)).await.unwrap_err();
        assert!(started.elapsed() >= LIMIT, "ended before the limit");
        let text = error.to_string();
        assert!(
            text.contains("get_tables") && text.contains("0.06 seconds"),
            "{text}"
        );
        // Operation and seconds only: nothing a SQL string or credential could be in
        assert!(!text.to_lowercase().contains("select"), "{text}");
        assert_eq!(
            meta.dropped.0.load(Ordering::SeqCst),
            1,
            "pending future dropped"
        );

        // Every async method is bounded, the defaulted hooks included
        for operation in [
            "schemas",
            "columns",
            "functions",
            "details",
            "qualifiers",
            "kinds",
        ] {
            let result = match operation {
                "schemas" => within_outer(timed.get_schemas()).await.err(),
                "columns" => within_outer(timed.get_columns("t", None)).await.err(),
                "functions" => within_outer(timed.get_functions(None)).await.err(),
                "details" => within_outer(timed.get_table_details("t", None)).await.err(),
                "qualifiers" => within_outer(timed.get_search_qualifiers()).await.err(),
                _ => within_outer(timed.get_table_kinds(&["k".to_string()]))
                    .await
                    .err(),
            };
            assert!(result.is_some(), "{operation} was not bounded");
        }
    }

    #[tokio::test]
    async fn optional_hooks_and_sync_context_are_forwarded() {
        let meta = FakeMeta::default();
        let timed = TimedMetadata::new(&meta, LIMIT);
        assert_eq!(timed.get_search_qualifiers().await.unwrap(), ["title"]);
        let kinds = timed.get_table_kinds(&["k".to_string()]).await.unwrap();
        assert_eq!(kinds["k"], "hash");
        assert_eq!(timed.default_schema().as_deref(), Some("public"));
        assert!(timed.supports_explain());
        assert_eq!(timed.limit(), LIMIT);
    }

    /// The default-trait hooks of a provider that does not override them stay
    /// the empty defaults through the wrapper.
    #[tokio::test]
    async fn provider_defaults_survive_the_wrapper() {
        struct Plain;
        #[async_trait]
        impl MetadataProvider for Plain {
            async fn get_schemas(&self) -> Result<Vec<String>, DatabaseError> {
                Ok(vec![])
            }
            async fn get_tables(&self, _: Option<&str>) -> Result<Vec<String>, DatabaseError> {
                Ok(vec![])
            }
            async fn get_columns(
                &self,
                _: &str,
                _: Option<&str>,
            ) -> Result<Vec<String>, DatabaseError> {
                Ok(vec![])
            }
            async fn get_functions(&self, _: Option<&str>) -> Result<Vec<String>, DatabaseError> {
                Ok(vec![])
            }
            async fn get_table_details(
                &self,
                _: &str,
                _: Option<&str>,
            ) -> Result<TableDetails, DatabaseError> {
                Ok(testing::details("t", 0))
            }
            fn supports_explain(&self) -> bool {
                false
            }
            fn default_schema(&self) -> Option<String> {
                None
            }
        }
        let timed = TimedMetadata::new(&Plain, LIMIT);
        assert!(timed.get_search_qualifiers().await.unwrap().is_empty());
        assert!(timed.get_table_kinds(&[]).await.unwrap().is_empty());
        assert!(!timed.supports_explain());
        assert_eq!(timed.default_schema(), None);
    }
}
