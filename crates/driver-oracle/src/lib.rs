//! Oracle Database implementation of the database abstraction layer.
//!
//! Oracle's thin client (the vendored `oracledb` crate, no Instant Client),
//! owned by one thread per session; see [`conn`].
//!
//! * `oracle://user:password@host:1521/SERVICE` (`/?sid=ORCL` for a SID),
//!   `oracle+tcps://` for TLS; 64-bit targets, Oracle Database 12.1 or later;
//! * statements are sent as typed, one at a time; a result is cut while it is
//!   fetched (`max_rows`, 100 000 unless the option says otherwise), never by
//!   rewriting the SQL;
//! * each statement is committed unless `autocommit=false` (see
//!   [`transaction`]);
//! * `--read-only` runs the textual guard and wraps every statement in a
//!   `SET TRANSACTION READ ONLY` transaction;
//! * Ctrl-C and the query timeout interrupt the running call and keep the
//!   session.
//!
//! Catalog browsing is in [`metadata`], value rendering in [`value`].

#[cfg(not(target_pointer_width = "64"))]
compile_error!(
    "DBCrust's Oracle connector (feature `oracle`) needs a 64-bit target: Oracle's thin client \
     does not support 32-bit platforms"
);

mod backend;
mod conn;
mod metadata;
#[cfg(test)]
mod peer_tests;
mod target;
#[cfg(test)]
mod tests;
mod thin;
mod transaction;
mod value;

use async_trait::async_trait;
use backend::{Connector, Limits, Outcome};
use conn::{Session, Settings};
use dbcrust_core::database::{
    ConnectionInfo, DatabaseClient, DatabaseError, DatabaseType, DisplayRows, MetadataProvider,
    ORACLE_SID_OPTION, ResultRequest, ServerInfo, StructuredQueryResult, connection_timeout_secs,
    validate_oracle_name,
};
use dbcrust_core::oracle_script::{TokenKind, is_plsql, lex, statements};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use target::Target;

pub use metadata::OracleMetadataProvider;

/// Longer than the session takes to interrupt a statement or to give up on it.
const TIMEOUT_GRACE: Duration = Duration::from_secs(15);

/// Oracle client: one session.
pub struct OracleClient {
    connection_info: ConnectionInfo,
    session: Arc<Session>,
    request: StdMutex<ResultRequest>,
    metadata_provider: OracleMetadataProvider,
}

/// How the client library connects to `target`.
fn thin_connector(target: &Target) -> Connector {
    let target = target.clone();
    Arc::new(move || thin::connect(&target))
}

async fn open_session(
    info: &ConnectionInfo,
    target: &Target,
    connector: Connector,
) -> Result<Arc<Session>, DatabaseError> {
    let session = Session::open(
        connector,
        Settings {
            place: format!("{}:{}/{}", target.host, target.port, target.service),
            autocommit: target.autocommit,
            read_only: target.read_only,
            connect_timeout: target.connect_timeout,
            hardened_timeout: connection_timeout_secs(&info.options).map(Duration::from_secs),
            interrupt_grace: conn::INTERRUPT_GRACE,
        },
    )
    .await?;
    Ok(Arc::new(session))
}

/// Pick up the current schema again, after `ALTER SESSION`.
async fn refresh_schema(session: &Session) -> Result<(), DatabaseError> {
    let rows = session
        .query(
            "SELECT SYS_CONTEXT('USERENV','CURRENT_SCHEMA') FROM dual",
            &[],
        )
        .await?;
    if let Some(schema) = rows
        .into_iter()
        .next()
        .and_then(|row| row.into_iter().next())
    {
        session.set_current_schema(schema.unwrap_or_default());
    }
    Ok(())
}

/// The row and cell limits of one statement, from what the caller said it does
/// with the result and the `max_rows` option (0 = none).
pub(crate) fn limits(request: ResultRequest, max_rows: usize) -> Limits {
    // `max_rows` gives way to `--max-rows` (0 = every row), never to the
    // default limit
    let ceiling = match request.rows {
        0 if request.explicit => 0,
        asked if request.explicit && max_rows > 0 && asked != usize::MAX => {
            max_rows.max(asked.saturating_add(1))
        }
        _ => max_rows,
    };
    // one row more than the caller keeps, so it sees there were more
    let keep = request.keep.map(|keep| keep.saturating_add(1));
    let (rows, report_cut) = match (ceiling, keep) {
        (0, None) => (0, false),
        (0, Some(keep)) => (keep, false),
        (ceiling, Some(keep)) if keep <= ceiling => (keep, false),
        (ceiling, _) => (ceiling, true),
    };
    Limits {
        rows,
        report_cut,
        lob_bytes: if request.machine {
            value::MACHINE_LOB_BYTES
        } else {
            value::SCREEN_LOB_BYTES
        },
    }
}

/// A SQL*Plus command, which the server does not know.
pub(crate) fn sqlplus_hint(statement: &str) -> Option<&'static str> {
    let (tokens, _) = lex(statement);
    let mut words = tokens.iter().filter(|t| t.kind != TokenKind::Comment);
    let first = words.next()?;
    let second = words.next();
    if first.is_word("exec")
        || first.is_word("execute") && !second.is_some_and(|t| t.is_word("immediate"))
    {
        Some("EXEC is a SQL*Plus command: write BEGIN procedure_name(…); END;")
    } else if first.is_word("desc") || first.is_word("describe") {
        Some("DESCRIBE is a SQL*Plus command: use \\d table_name")
    } else if first.is_word("show") {
        Some("SHOW is a SQL*Plus command: query V$PARAMETER, USER_ERRORS or SYS_CONTEXT instead")
    } else if first.is_word("set")
        && second.is_some_and(|t| t.is_word("serveroutput") || t.is_word("linesize"))
    {
        Some("this SET is a SQL*Plus command and has no meaning here (DBMS_OUTPUT is not shown)")
    } else {
        None
    }
}

fn alters_the_session(statement: &str) -> bool {
    let (tokens, _) = lex(statement);
    let mut words = tokens.iter().filter(|t| t.kind != TokenKind::Comment);
    words.next().is_some_and(|t| t.is_word("alter"))
        && words.next().is_some_and(|t| t.is_word("session"))
}

/// What [`DatabaseClient::test_query`] says about a statement it cannot check.
pub(crate) const NOT_CHECKABLE: &str = "Oracle cannot check this statement without running it \
                                        (only SELECT, WITH, INSERT, UPDATE, DELETE and MERGE are \
                                        checked)";

/// Whether the server can parse `statement` without running it.
fn can_be_checked(statement: &str) -> bool {
    let (tokens, _) = lex(statement);
    let first = tokens
        .iter()
        .find(|t| t.kind != TokenKind::Comment && !t.is_punct('('));
    first.is_some_and(|first| {
        ["select", "with", "insert", "update", "delete", "merge"]
            .iter()
            .any(|word| first.is_word(word))
    }) && !is_plsql(&tokens)
}

/// The name of the PL/SQL unit a `CREATE` statement defines, as the catalog
/// spells it: `(owner, name)`.
pub(crate) fn created_unit(statement: &str) -> Option<(Option<String>, String)> {
    let (tokens, _) = lex(statement);
    let tokens: Vec<_> = tokens
        .into_iter()
        .filter(|token| token.kind != TokenKind::Comment)
        .collect();
    if !tokens.first()?.is_word("create") || !is_plsql(&tokens) {
        return None;
    }
    // the unit is what follows the modifiers: a Java or JavaScript module has
    // functions in its body, which are not units of the schema
    let unit = tokens.iter().position(|token| {
        [
            "procedure",
            "function",
            "package",
            "trigger",
            "type",
            "java",
            "mle",
        ]
        .iter()
        .any(|word| token.is_word(word))
    })?;
    if tokens[unit].is_word("java") || tokens[unit].is_word("mle") {
        return None;
    }
    let mut rest = tokens[unit + 1..].iter().peekable();
    if rest.peek().is_some_and(|token| token.is_word("body")) {
        rest.next();
    }
    // `IF NOT EXISTS` (23ai)
    if rest.next_if(|token| token.is_word("if")).is_some() {
        rest.next_if(|token| token.is_word("not"));
        rest.next_if(|token| token.is_word("exists"));
    }
    let fold = |token: &dbcrust_core::oracle_script::Token<'_>| {
        let name = token.name()?;
        Some(if token.kind == TokenKind::Quoted {
            name.to_string()
        } else {
            name.to_uppercase()
        })
    };
    let first = fold(rest.next()?)?;
    if rest.peek().is_some_and(|token| token.is_punct('.')) {
        rest.next();
        let name = fold(rest.next()?)?;
        Some((Some(first), name))
    } else {
        Some((None, first))
    }
}

fn status(text: &str) -> StructuredQueryResult {
    StructuredQueryResult {
        columns: vec!["Status".to_string()],
        rows: vec![vec![Some(text.to_string())]],
    }
}

fn result_of(outcome: Outcome) -> StructuredQueryResult {
    if !outcome.columns.is_empty() {
        StructuredQueryResult {
            columns: outcome.columns,
            rows: outcome.rows,
        }
    } else if let Some(count) = outcome.rows_affected {
        StructuredQueryResult {
            columns: vec!["Rows affected".to_string()],
            rows: vec![vec![Some(count.to_string())]],
        }
    } else {
        status("OK")
    }
}

impl OracleClient {
    /// Connect to the database `connection_info` names.
    pub async fn new(connection_info: ConnectionInfo) -> Result<Self, DatabaseError> {
        let target = Target::from_info(&connection_info)?;
        let connector = thin_connector(&target);
        Self::open(connection_info, target, connector).await
    }

    async fn open(
        connection_info: ConnectionInfo,
        target: Target,
        connector: Connector,
    ) -> Result<Self, DatabaseError> {
        let session = open_session(&connection_info, &target, connector).await?;
        Ok(Self {
            connection_info,
            metadata_provider: OracleMetadataProvider::new(session.clone()),
            session,
            request: StdMutex::new(ResultRequest::default()),
        })
    }

    fn max_rows(&self) -> usize {
        self.connection_info
            .options
            .get("max_rows")
            .and_then(|value| value.parse().ok())
            .unwrap_or(target::DEFAULT_MAX_ROWS)
    }

    /// Run the one statement of `sql`; the flag says the result was cut.
    async fn execute(&self, sql: &str) -> Result<(StructuredQueryResult, bool), DatabaseError> {
        // one request: the next statement starts from the engine's own limits
        let request = std::mem::take(
            &mut *self
                .request
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        );
        let parts = statements(sql);
        let statement = match parts.as_slice() {
            [] => return Ok((StructuredQueryResult::default(), false)),
            [one] => &sql[one.range.clone()],
            _ => {
                return Err(DatabaseError::QueryError(
                    "send one statement at a time".to_string(),
                ));
            }
        };
        if let Some(hint) = sqlplus_hint(statement) {
            return Err(DatabaseError::QueryError(hint.to_string()));
        }
        if self.session.settings().read_only {
            dbcrust_core::safety::check_read_only(statement, &DatabaseType::Oracle)
                .map_err(|violation| DatabaseError::QueryError(violation.to_string()))?;
        }
        let limits = limits(request, self.max_rows());
        let outcome = self.session.run(statement, limits).await?;
        let cut = outcome.cut;
        if cut {
            tracing::warn!(
                "Oracle result cut at {} rows (`max_rows` option; 0 = no limit)",
                limits.rows
            );
        }
        if alters_the_session(statement) {
            refresh_schema(&self.session).await?;
        }
        if let Some((owner, name)) = created_unit(statement) {
            if let Some(errors) = self.compile_errors(owner.as_deref(), &name).await {
                return Ok((errors, false));
            }
        }
        Ok((result_of(outcome), cut))
    }

    /// Oracle creates a PL/SQL unit that does not compile: show why.
    async fn compile_errors(
        &self,
        owner: Option<&str>,
        name: &str,
    ) -> Option<StructuredQueryResult> {
        let owner = owner.map_or_else(|| self.session.current_schema(), str::to_string);
        let rows = self
            .session
            .query(
                "SELECT type, line, position, text FROM all_errors \
                 WHERE owner = :1 AND name = :2 AND attribute = 'ERROR' \
                 ORDER BY type, sequence",
                &[&owner, name],
            )
            .await
            .ok()?;
        if rows.is_empty() {
            return None;
        }
        Some(StructuredQueryResult {
            columns: ["Created with errors", "Line", "Column", "Message"]
                .map(str::to_string)
                .to_vec(),
            rows,
        })
    }

    fn explain_unsupported(&self) -> DatabaseError {
        DatabaseError::FeatureNotSupported {
            database_type: DatabaseType::Oracle,
            feature: "EXPLAIN".to_string(),
        }
    }
}

#[async_trait]
impl DatabaseClient for OracleClient {
    fn timeout_grace(&self, _sql: &str) -> Duration {
        TIMEOUT_GRACE
    }

    fn prepare_result(&self, request: ResultRequest) {
        *self
            .request
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = request;
    }

    async fn execute_query_display(&self, sql: &str) -> Result<DisplayRows, DatabaseError> {
        let (result, cut) = self.execute(sql).await?;
        Ok(result.into_sql_display(self.null_display()).with_cut(cut))
    }

    async fn execute_query_structured(
        &self,
        sql: &str,
    ) -> Result<StructuredQueryResult, DatabaseError> {
        Ok(self.execute(sql).await?.0)
    }

    async fn execute_query_structured_cut(
        &self,
        sql: &str,
    ) -> Result<(StructuredQueryResult, bool), DatabaseError> {
        self.execute(sql).await
    }

    async fn test_query(&self, sql: &str) -> Result<(), DatabaseError> {
        let parts = statements(sql);
        let [one] = parts.as_slice() else {
            return Err(DatabaseError::QueryError(
                "send one statement at a time".to_string(),
            ));
        };
        let statement = &sql[one.range.clone()];
        if !can_be_checked(statement) {
            return Err(DatabaseError::QueryError(NOT_CHECKABLE.to_string()));
        }
        if self.session.settings().read_only {
            dbcrust_core::safety::check_read_only(statement, &DatabaseType::Oracle)
                .map_err(|violation| DatabaseError::QueryError(violation.to_string()))?;
        }
        self.session.parse(statement).await
    }

    async fn explain_query(&self, _sql: &str) -> Result<Vec<Vec<String>>, DatabaseError> {
        Err(self.explain_unsupported())
    }

    async fn explain_query_raw(&self, _sql: &str) -> Result<Vec<Vec<String>>, DatabaseError> {
        Err(self.explain_unsupported())
    }

    /// `\l`: the schemas (a service holds no databases to list).
    async fn list_databases(&self) -> Result<Vec<Vec<String>>, DatabaseError> {
        let schemas = self.metadata_provider.get_schemas().await?;
        // read after the query: it may have reconnected
        let current = self.session.current_schema();
        let mut table = vec![vec!["Name".to_string(), "Current".to_string()]];
        for name in schemas {
            let marker = if name == current { "*" } else { "" };
            table.push(vec![name, marker.to_string()]);
        }
        Ok(table)
    }

    /// `\c NAME`: a new session on another service of the same listener.
    async fn connect_to_database(&mut self, database: &str) -> Result<(), DatabaseError> {
        let service = validate_oracle_name(database, "service name")?;
        let mut info = self.connection_info.clone();
        info.database = Some(service);
        info.options.remove(ORACLE_SID_OPTION);
        let next = Self::new(info).await?;
        let previous = std::mem::replace(self, next);
        previous.session.close().await;
        Ok(())
    }

    fn get_current_database(&self) -> String {
        self.connection_info.database.clone().unwrap_or_default()
    }

    fn get_connection_info(&self) -> &ConnectionInfo {
        &self.connection_info
    }

    fn get_metadata_provider(&self) -> &dyn MetadataProvider {
        &self.metadata_provider
    }

    async fn is_connected(&self) -> bool {
        !self.session.is_closed() && self.session.query("SELECT 1 FROM dual", &[]).await.is_ok()
    }

    async fn close(&mut self) -> Result<(), DatabaseError> {
        self.session.close().await;
        Ok(())
    }

    async fn get_server_info(&self) -> Result<ServerInfo, DatabaseError> {
        let mut info = ServerInfo::new("Oracle".to_string(), self.session.server_version());
        info.supports_transactions = true;
        info.supports_roles = true;
        info.parse_version_numbers();
        let settings = self.session.settings();
        let sid = self.connection_info.options.contains_key(ORACLE_SID_OPTION);
        let yes_no = |value: bool| if value { "yes" } else { "no" }.to_string();
        for (key, value) in [
            (
                if sid { "sid" } else { "service" },
                self.get_current_database(),
            ),
            ("current_schema", self.session.current_schema()),
            ("tls", yes_no(self.connection_info.use_tls)),
            ("autocommit", yes_no(settings.autocommit)),
            ("read_only", yes_no(settings.read_only)),
        ] {
            info.additional_info.insert(key.to_string(), value);
        }
        Ok(info)
    }
}
