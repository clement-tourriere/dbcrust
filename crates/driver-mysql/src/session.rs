//! The MySQL/MariaDB session: ONE connection, held explicitly.
//!
//! A transaction, `SET @x`, a temporary table, `USE db` and `LAST_INSERT_ID()`
//! live on a server connection, so a session is that connection and nothing
//! else (no pool: a pool may hand a statement a *different* connection without
//! saying so, and a statement that finds its `BEGIN` gone would autocommit).
//!
//! Every statement goes through [`SessionHandle::execute`], in this order,
//! under one lock:
//!
//! 1. wait for a `KILL QUERY` still on its way (bounded);
//! 2. take the connection and verify it (`ping`, bounded; a connection whose
//!    previous statement never finished is not trusted);
//! 3. if it is gone: open a replacement (bounded), and if the old one had an
//!    open transaction (or `autocommit=0`) remember that it was lost;
//! 4. a user statement that finds the transaction lost is **refused** (not
//!    run: it would autocommit); the next one runs normally;
//! 5. only then run the statement, on that same connection.
//!
//! The statement runs in a loop that watches Ctrl-C and the query limit: on
//! either it asks the server (from a second connection) to `KILL QUERY` it and
//! waits, bounded, for the statement to end with the server's error. Nothing in
//! here awaits a connection's `close()` without a limit.

use dbcrust_core::database::{DatabaseError, interrupt_flag, query_timeout};
use sqlx::mysql::{MySqlConnectOptions, MySqlConnection, MySqlRow};
use sqlx::{ConnectOptions, Connection, Executor};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tracing::debug;

/// Opening a connection and setting it up (the limit of v0.40.0's pool).
pub(crate) const CONNECT_LIMIT: Duration = Duration::from_secs(10);
/// Verifying that the held connection still answers.
const PING_LIMIT: Duration = Duration::from_secs(5);
/// Opening the second connection that sends `KILL QUERY`, and the kill itself.
const KILL_LIMIT: Duration = Duration::from_secs(3);
/// How long a killed statement has to end before its connection is dropped.
const CANCEL_GRACE: Duration = Duration::from_secs(5);
/// How long a `KILL QUERY` already on its way is waited for.
const PENDING_KILL_LIMIT: Duration = Duration::from_secs(5);
/// How long `close` lets a polite `COM_QUIT` take.
const CLOSE_LIMIT: Duration = Duration::from_secs(2);
/// How far past `--timeout` a statement may run before the client kills it,
/// when the server was asked to stop it at the limit itself.
const SERVER_LIMIT_SLACK: Duration = Duration::from_secs(1);

/// What a driver caller may wait for beyond the query limit (the largest total
/// of the bounds above): the app's own backstop must not fire before the
/// driver has finished its own cancellation.
pub(crate) const WORST_CASE_CANCELLATION: Duration = Duration::from_secs(30);

/// MySQL error 3024 (`ER_QUERY_TIMEOUT`, `max_execution_time`) and MariaDB's
/// 1969 (`ER_STATEMENT_TIMEOUT`, `max_statement_time`): the server stopped the
/// statement at its time limit.
pub(crate) const SERVER_TIMEOUT_CODES: [u16; 2] = [3024, 1969];
/// MySQL/MariaDB error 1317 (`ER_QUERY_INTERRUPTED`): `KILL QUERY` stopped it.
const QUERY_INTERRUPTED: u16 = 1317;

/// What the user is told when the session's connection had to be replaced
/// with a transaction open.
pub(crate) const LOST_TRANSACTION: &str = "the connection was replaced (a statement was interrupted or the server closed it), so the open transaction was rolled back and session settings were lost; the statement was not run. Start again with BEGIN";

/// The server's error number: the real one from MySQL's error packet, else a
/// numeric `code()` (what a driver that has no packet reports).
pub(crate) fn server_error_number(db: &dyn sqlx::error::DatabaseError) -> Option<u16> {
    db.try_downcast_ref::<sqlx::mysql::MySqlDatabaseError>()
        .map(|mysql| mysql.number())
        .or_else(|| db.code().and_then(|code| code.parse().ok()))
}

pub(crate) fn db_err(error: sqlx::Error) -> DatabaseError {
    DatabaseError::driver(dbcrust_core::database::DatabaseType::MySQL, error)
}

fn error_number(error: &sqlx::Error) -> Option<u16> {
    match error {
        sqlx::Error::Database(db) => server_error_number(db.as_ref()),
        _ => None,
    }
}

/// Did the server stop the statement at its own time limit?
pub(crate) fn is_server_timeout(error: &sqlx::Error) -> bool {
    error_number(error).is_some_and(|n| SERVER_TIMEOUT_CODES.contains(&n))
}

/// MySQL error 1295 (`ER_UNSUPPORTED_PS`): the statement cannot go through the
/// prepared-statement protocol (`BEGIN`, `LOCK TABLES`, `KILL`, …). It is
/// refused before anything runs, so the same text can be sent as a plain query.
fn is_unsupported_in_prepared_protocol(error: &sqlx::Error) -> bool {
    error_number(error) == Some(1295)
}

/// A boxed future: the futures of sqlx's `Executor` impls on `&mut
/// MySqlConnection` are not provably `Send` for every lifetime once they sit
/// inside a trait method's future, and boxing them where the lifetime is
/// concrete settles that.
type Fut<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

/// All rows of a result stream (`fetch` rather than `fetch_all`: its stream is
/// already boxed and `Send`, which the `fetch_all` future is not provably for
/// every lifetime inside an `async fn` of a trait method's future).
async fn drain(
    mut stream: futures_util::stream::BoxStream<'_, Result<MySqlRow, sqlx::Error>>,
) -> Result<Vec<MySqlRow>, sqlx::Error> {
    use futures_util::TryStreamExt;
    let mut rows = Vec::new();
    while let Some(row) = stream.try_next().await? {
        rows.push(row);
    }
    Ok(rows)
}

/// `fetch_all` over the prepared protocol, and over the text protocol for a
/// statement the prepared one refuses.
fn fetch_all_any_protocol<'a>(
    conn: &'a mut MySqlConnection,
    sql: &'a str,
) -> Fut<'a, Result<Vec<MySqlRow>, sqlx::Error>> {
    Box::pin(async move {
        match drain(sqlx::query(sqlx::AssertSqlSafe(sql)).fetch(&mut *conn)).await {
            Err(error) if is_unsupported_in_prepared_protocol(&error) => {
                drain(sqlx::raw_sql(sqlx::AssertSqlSafe(sql)).fetch(&mut *conn)).await
            }
            other => other,
        }
    })
}

/// A new connection, set up for the session.
fn open_connection<'a>(
    config: &'a SessionConfig,
    database: &'a str,
) -> Fut<'a, Result<(MySqlConnection, u64), sqlx::Error>> {
    Box::pin(async move {
        let options = config.options.clone();
        let options = if database.is_empty() {
            options
        } else {
            options.database(database)
        };
        let mut conn = options.connect().await?;
        conn.execute("SET SESSION sql_mode = 'TRADITIONAL'").await?;
        // The query cache may be disabled or gone: best effort
        let _ = conn.execute("SET SESSION query_cache_type = ON").await;
        if config.read_only {
            conn.execute("SET SESSION TRANSACTION READ ONLY").await?;
        }
        if let Some(secs) = config.broker_timeout_secs {
            // MySQL: milliseconds, SELECT only; MariaDB: seconds
            // under another name. Each is best effort.
            let _ = conn
                .execute(sqlx::AssertSqlSafe(format!(
                    "SET SESSION max_execution_time = {}",
                    secs * 1000
                )))
                .await;
            let _ = conn
                .execute(sqlx::AssertSqlSafe(format!(
                    "SET SESSION max_statement_time = {secs}"
                )))
                .await;
        }
        let id: (u64,) = sqlx::query_as("SELECT CONNECTION_ID()")
            .fetch_one(&mut conn)
            .await?;
        Ok((conn, id.0))
    })
}

/// `KILL QUERY id` from a second connection.
fn send_kill(options: MySqlConnectOptions, id: u64) -> Fut<'static, Result<(), sqlx::Error>> {
    Box::pin(async move {
        let mut side = options.connect().await?;
        side.execute(sqlx::AssertSqlSafe(format!("KILL QUERY {id}")))
            .await?;
        // dropped, not closed: a close may wait on a peer that is gone
        Ok(())
    })
}

/// `SET SESSION variable = value`: `Ok(false)` when the server refuses the
/// variable, an error when the connection broke.
fn try_set<'a>(
    conn: &'a mut MySqlConnection,
    variable: &'a str,
    value: u64,
) -> Fut<'a, Result<bool, sqlx::Error>> {
    Box::pin(async move {
        let statement = format!("SET SESSION {variable} = {value}");
        match tokio::time::timeout(
            PING_LIMIT,
            drain(sqlx::raw_sql(sqlx::AssertSqlSafe(statement)).fetch(conn)),
        )
        .await
        {
            Ok(Ok(_)) => Ok(true),
            Ok(Err(sqlx::Error::Database(_))) => Ok(false),
            Ok(Err(other)) => Err(other),
            Err(_) => Err(sqlx::Error::PoolTimedOut),
        }
    })
}

/// The columns the server says `sql` would return.
fn describe_columns<'a>(
    conn: &'a mut MySqlConnection,
    sql: &'a str,
) -> Fut<'a, Result<Vec<String>, sqlx::Error>> {
    Box::pin(async move {
        use sqlx::{Column, Statement};
        let statement = conn
            .prepare(sqlx::SqlSafeStr::into_sql_str(sqlx::AssertSqlSafe(sql)))
            .await?;
        Ok(statement
            .columns()
            .iter()
            .map(|column| column.name().to_string())
            .collect())
    })
}

/// Did the error end the connection (as opposed to the server answering with
/// an error packet, which leaves it in sync)?
fn connection_is_gone(error: &sqlx::Error) -> bool {
    !matches!(
        error,
        sqlx::Error::Database(_)
            | sqlx::Error::RowNotFound
            | sqlx::Error::ColumnNotFound(_)
            | sqlx::Error::ColumnIndexOutOfBounds { .. }
            | sqlx::Error::ColumnDecode { .. }
            | sqlx::Error::Decode(_)
            | sqlx::Error::TypeNotFound { .. }
    )
}

/// Which server-side statement time limit this server has, learned the first
/// time one is set.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ServerLimit {
    Unknown,
    /// MySQL: `max_execution_time` in milliseconds, SELECT only
    MySql,
    /// MariaDB: `max_statement_time` in seconds
    MariaDb,
    /// Neither accepted the setting: the client limit is the limit
    None,
}

/// A statement the server's time limit applies to on every flavour: a
/// `SELECT` (MySQL's `max_execution_time` covers nothing else).
pub(crate) fn is_server_limited_statement(sql: &str) -> bool {
    tokens(sql)
        .iter()
        .find_map(Tok::as_word)
        .is_some_and(|word| word == "select" || word == "with")
}

/// A token of MySQL's own lexical grammar, as far as the session needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Tok {
    /// A bare word or number, lowercased
    Word(String),
    /// A `'string'` or `"string"` (its content)
    Quoted(String),
    /// A `` `identifier` `` (its content)
    Ident(String),
    Sym(char),
}

impl Tok {
    fn as_word(&self) -> Option<&str> {
        match self {
            Tok::Word(word) => Some(word),
            _ => None,
        }
    }
}

/// MySQL's tokens of `sql`: comments are gone (`-- ` and `#` to the end of the
/// line, `/* */`), except that an executable comment (`/*!50000 … */`, and
/// MariaDB's `/*M! … */`) is code the server runs, so its content counts.
pub(crate) fn tokens(sql: &str) -> Vec<Tok> {
    tokens_with(sql, false)
}

/// [`tokens`], with the words as typed when `keep_case` (a database's name is
/// case-sensitive on most servers).
fn tokens_with(sql: &str, keep_case: bool) -> Vec<Tok> {
    let chars: Vec<char> = sql.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    let mut in_executable = false;
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        match c {
            _ if c.is_whitespace() => i += 1,
            '#' => {
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
            }
            '-' if next == Some('-')
                && chars
                    .get(i + 2)
                    .is_none_or(|c| c.is_whitespace() || c.is_control()) =>
            {
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
            }
            '*' if in_executable && next == Some('/') => {
                in_executable = false;
                i += 2;
            }
            '/' if next == Some('*') => {
                let marker = chars.get(i + 2).copied();
                let maria = marker == Some('M') && chars.get(i + 3) == Some(&'!');
                if marker == Some('!') || maria {
                    // `/*!50000 code */`: the version digits are not code
                    in_executable = true;
                    i += if maria { 4 } else { 3 };
                    while i < chars.len() && chars[i].is_ascii_digit() {
                        i += 1;
                    }
                } else {
                    i += 2;
                    while i < chars.len() && !(chars[i] == '*' && chars.get(i + 1) == Some(&'/')) {
                        i += 1;
                    }
                    i += 2;
                }
            }
            '\'' | '"' | '`' => {
                let quote = c;
                let mut content = String::new();
                i += 1;
                while i < chars.len() {
                    let ch = chars[i];
                    if ch == quote {
                        if chars.get(i + 1) == Some(&quote) {
                            content.push(quote);
                            i += 2;
                            continue;
                        }
                        break;
                    }
                    if ch == '\\' && quote != '`' && i + 1 < chars.len() {
                        content.push(chars[i + 1]);
                        i += 2;
                        continue;
                    }
                    content.push(ch);
                    i += 1;
                }
                i += 1;
                out.push(if quote == '`' {
                    Tok::Ident(content)
                } else {
                    Tok::Quoted(content)
                });
            }
            _ if c.is_alphanumeric() || c == '_' || c == '$' => {
                let start = i;
                while i < chars.len()
                    && (chars[i].is_alphanumeric() || chars[i] == '_' || chars[i] == '$')
                {
                    i += 1;
                }
                let word: String = chars[start..i].iter().collect();
                out.push(Tok::Word(if keep_case {
                    word
                } else {
                    word.to_lowercase()
                }));
            }
            _ => {
                out.push(Tok::Sym(c));
                i += 1;
            }
        }
    }
    out
}

/// What a statement does to the session's transaction state, judged by its
/// words. Only used to say "an open transaction may have been lost" and to
/// refuse the next statement once; never to decide what may run.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Effect {
    /// `Some(true)`: starts a transaction; `Some(false)`: ends it (an explicit
    /// `COMMIT`/`ROLLBACK`, or an implicit commit by DDL, `LOCK TABLES`, …)
    pub transaction: Option<bool>,
    /// `Some(false)`: `SET autocommit = 0` (every statement is now part of a
    /// transaction until it is set back); `Some(true)`: set back.
    pub autocommit: Option<bool>,
    /// The database the statement selected (`USE db`)
    pub use_database: bool,
    /// The name `USE` was given
    pub use_target: Option<String>,
}

pub(crate) fn statement_effect(sql: &str) -> Effect {
    let tokens = tokens(sql);
    let words: Vec<&str> = tokens.iter().filter_map(Tok::as_word).collect();
    let mut effect = Effect::default();
    // `statement` starts with a word, or with `(` like `(SELECT 1)`
    let Some(Tok::Word(first)) = tokens.first() else {
        return effect;
    };
    let second = words.get(1).copied();
    match first.as_str() {
        "begin" => effect.transaction = Some(true),
        "start" if second == Some("transaction") => effect.transaction = Some(true),
        "commit" | "rollback" => {
            // `ROLLBACK TO SAVEPOINT x` keeps the transaction open
            let to_savepoint = first.as_str() == "rollback"
                && words
                    .iter()
                    .skip(1)
                    .any(|w| *w == "to" || *w == "savepoint");
            // `COMMIT AND CHAIN` starts the next transaction at once
            // (`AND NO CHAIN` does not)
            let chain = words.windows(2).any(|pair| pair == ["and", "chain"]);
            if !to_savepoint {
                effect.transaction = Some(chain);
            }
        }
        "use" => {
            effect.use_database = true;
            effect.use_target = tokens_with(sql, true).get(1).and_then(|token| match token {
                Tok::Word(name) | Tok::Quoted(name) | Tok::Ident(name) => Some(name.clone()),
                Tok::Sym(_) => None,
            });
        }
        // DDL and the like commit implicitly (a TEMPORARY table does not)
        "create" | "drop" if second == Some("temporary") => {}
        "create" | "alter" | "drop" | "truncate" | "rename" | "grant" | "revoke" | "lock"
        | "unlock" | "analyze" | "optimize" | "repair" => effect.transaction = Some(false),
        "set" => {
            // `autocommit` `=`|`:=` value, the value bare or quoted
            for (at, token) in tokens.iter().enumerate() {
                if token.as_word() != Some("autocommit") {
                    continue;
                }
                let mut value_at = at + 1;
                if tokens.get(value_at) == Some(&Tok::Sym(':')) {
                    value_at += 1;
                }
                if tokens.get(value_at) != Some(&Tok::Sym('=')) {
                    continue;
                }
                let value = match tokens.get(value_at + 1) {
                    Some(Tok::Word(value)) | Some(Tok::Quoted(value)) => value.to_lowercase(),
                    _ => continue,
                };
                match value.as_str() {
                    "0" | "off" | "false" => effect.autocommit = Some(false),
                    "1" | "on" | "true" => {
                        effect.autocommit = Some(true);
                        // switching it on commits what was open
                        effect.transaction = Some(false);
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
    effect
}

/// Everything needed to open (another) connection.
pub(crate) struct SessionConfig {
    /// Host, credentials, TLS: no database (each connection selects its own)
    pub options: MySqlConnectOptions,
    pub read_only: bool,
    /// The broker's per-connection time limit, which is never overridden
    pub broker_timeout_secs: Option<u64>,
}

struct Session {
    conn: Option<MySqlConnection>,
    connection_id: u64,
    /// How many connections have been opened for this session
    generation: u64,
    in_transaction: bool,
    autocommit_off: bool,
    /// The connection that held an open transaction (or `autocommit=0`) was
    /// replaced: the next user statement is refused once
    lost_transaction: bool,
    /// A statement was started on the connection and not seen to finish
    dirty: bool,
    /// The database `USE` selected last, which a replacement connection selects again
    selected_database: String,
    server_limit: ServerLimit,
    /// The limit the connection currently carries, in seconds (0 = none)
    limit_secs: u64,
}

/// Who is asking: a statement of the user (refused when it would run outside
/// the transaction it was typed in) or the client's own bookkeeping (metadata,
/// a connectivity check), which never consumes that refusal.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    User,
    Internal,
}

pub(crate) struct SessionHandle {
    config: SessionConfig,
    inner: tokio::sync::Mutex<Session>,
    /// The server's id of the current connection (what `KILL QUERY` needs;
    /// readable without the lock, which the running statement holds)
    connection_id: AtomicU64,
    pending_kill: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// What the client told the user about the session itself (a replaced
    /// connection), in order
    notices: std::sync::Mutex<Vec<String>>,
}

/// MySQL error 1049 (`ER_BAD_DB_ERROR`): the database does not exist.
const UNKNOWN_DATABASE: u16 = 1049;

/// What a replaced connection has lost, when no transaction was open.
pub(crate) const REPLACED_CONNECTION: &str = "the connection to the server was lost and has been replaced: session variables, locks and temporary tables are gone";

/// Armed while a statement runs: dropped before it finished, the future was
/// cancelled from outside (the app's backstop) with the statement still
/// running on the server. It then asks the server to stop it and leaves the
/// task to be waited for by whatever comes next (`ensure_ready`, `close`).
struct StatementGuard {
    handle: Arc<SessionHandle>,
    armed: bool,
}

impl StatementGuard {
    fn finish(mut self) {
        self.armed = false;
    }
}

impl Drop for StatementGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let id = self.handle.connection_id.load(Ordering::Relaxed);
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        if id == 0 {
            return;
        }
        let handle = self.handle.clone();
        let task = runtime.spawn(async move {
            handle.kill_query(id).await;
        });
        if let Ok(mut slot) = self.handle.pending_kill.lock() {
            *slot = Some(task);
        }
    }
}

enum Outcome {
    Done(Result<Vec<MySqlRow>, sqlx::Error>),
    /// The statement ignored the kill: the connection is dropped
    Abandoned,
}

#[derive(Clone, Copy)]
enum Reason {
    Interrupted,
    TimedOut(Duration),
}

impl SessionHandle {
    /// Open the session's first connection (selecting `database`).
    pub(crate) async fn open(
        mut config: SessionConfig,
        database: &str,
    ) -> Result<Arc<Self>, DatabaseError> {
        // sqlx keeps a prepared statement per statement text, and the server
        // binds a prepared statement to the database that was selected when
        // it was prepared: after `USE`, the same text would keep running in
        // the OLD database. Nothing is cached (every statement is prepared,
        // run and closed), so a statement always means what it says now.
        config.options = config.options.statement_cache_capacity(0);
        let handle = Arc::new(Self {
            config,
            inner: tokio::sync::Mutex::new(Session {
                conn: None,
                connection_id: 0,
                generation: 0,
                in_transaction: false,
                autocommit_off: false,
                lost_transaction: false,
                dirty: false,
                selected_database: database.to_string(),
                server_limit: ServerLimit::Unknown,
                limit_secs: 0,
            }),
            connection_id: AtomicU64::new(0),
            pending_kill: std::sync::Mutex::new(None),
            notices: std::sync::Mutex::new(Vec::new()),
        });
        {
            let mut session = handle.inner.lock().await;
            handle
                .replace_connection(&mut session, database, false)
                .await?;
            // the first connection is not a replacement
            session.generation = 1;
        }
        Ok(handle)
    }

    /// Open a connection to `database`, set it up and install it as the
    /// session's. Bounded; any failure leaves the session without one.
    /// With `fallback`, a database that no longer exists is not an obstacle:
    /// the session opens with no database selected (`USE x`, `\c x` and
    /// `CREATE DATABASE` can then be run) and the user is told.
    async fn replace_connection(
        &self,
        session: &mut Session,
        database: &str,
        fallback: bool,
    ) -> Result<(), DatabaseError> {
        // the old connection is gone either way
        session.conn = None;
        self.connection_id.store(0, Ordering::Relaxed);
        let mut selected = database;
        let (conn, id) = loop {
            let attempt = open_connection(&self.config, selected);
            match tokio::time::timeout(CONNECT_LIMIT, attempt).await {
                Ok(Ok(opened)) => break opened,
                Ok(Err(error)) => {
                    if fallback
                        && !selected.is_empty()
                        && error_number(&error) == Some(UNKNOWN_DATABASE)
                    {
                        self.announce(format!(
                            "the database `{selected}` no longer exists: no database is selected"
                        ));
                        selected = "";
                        continue;
                    }
                    return Err(DatabaseError::ConnectionError(error.to_string()));
                }
                Err(_) => {
                    return Err(DatabaseError::ConnectionError(format!(
                        "connecting to the MySQL server timed out after {}s",
                        CONNECT_LIMIT.as_secs()
                    )));
                }
            }
        };
        session.conn = Some(conn);
        session.connection_id = id;
        self.connection_id.store(id, Ordering::Relaxed);
        session.generation += 1;
        session.dirty = false;
        // a new connection carries no limit of ours: it is armed again
        session.limit_secs = 0;
        session.selected_database = selected.to_string();
        Ok(())
    }

    /// Tell the user something about the session itself (stderr; the GUI and
    /// the library do not read it) and keep it for whoever asks.
    fn announce(&self, notice: String) {
        eprintln!("dbcrust: {notice}");
        if let Ok(mut notices) = self.notices.lock() {
            notices.push(notice);
        }
    }

    /// The notices so far, oldest first.
    #[cfg(test)]
    pub(crate) fn notices(&self) -> Vec<String> {
        self.notices.lock().map(|n| n.clone()).unwrap_or_default()
    }

    /// Steps 1 to 4 of the module's contract.
    async fn ensure_ready(
        &self,
        session: &mut Session,
        kind: Kind,
        database: Option<&str>,
    ) -> Result<(), DatabaseError> {
        // 1. a KILL QUERY on its way finishes first (a statement of ours may
        //    still be dying on the server and holding locks)
        let pending = self.pending_kill.lock().ok().and_then(|mut s| s.take());
        if let Some(task) = pending {
            let _ = tokio::time::timeout(PENDING_KILL_LIMIT, task).await;
        }
        // 2. verify
        if let Some(conn) = session.conn.as_mut() {
            // the answer to the ping is only read once it arrives: until then
            // the connection is not in sync, and if this future is dropped
            // (the app's backstop) it stays marked so
            let alive = !session.dirty && {
                session.dirty = true;
                let answered = matches!(
                    tokio::time::timeout(PING_LIMIT, conn.ping()).await,
                    Ok(Ok(()))
                );
                session.dirty = !answered;
                answered
            };
            if !alive {
                debug!("[MySqlClient] the session connection is gone or not in sync");
                // never awaited: the socket closes with the value
                session.conn = None;
                self.connection_id.store(0, Ordering::Relaxed);
            }
        }
        // 3. replace
        if session.conn.is_none() {
            let mut replaced = false;
            if session.in_transaction || session.autocommit_off {
                session.lost_transaction = true;
            } else if session.generation > 0 {
                replaced = true;
            }
            session.in_transaction = false;
            session.autocommit_off = false;
            let wanted = database
                .map(str::to_string)
                .unwrap_or_else(|| session.selected_database.clone());
            // a database the user asked for is not substituted; the one the
            // session was left in may be gone
            self.replace_connection(session, &wanted, database.is_none())
                .await?;
            // only now: a replacement that failed has replaced nothing, and
            // the next statement (which tries again) says it
            if replaced {
                self.announce(REPLACED_CONNECTION.to_string());
            }
        }
        // 4. refuse
        if kind == Kind::User && std::mem::take(&mut session.lost_transaction) {
            return Err(DatabaseError::QueryError(LOST_TRANSACTION.to_string()));
        }
        Ok(())
    }

    /// `KILL QUERY id` from a second connection; bounded, best effort.
    async fn kill_query(&self, id: u64) -> bool {
        let kill = send_kill(self.config.options.clone(), id);
        match tokio::time::timeout(KILL_LIMIT, kill).await {
            Ok(Ok(())) => true,
            Ok(Err(error)) => {
                debug!("[MySqlClient] KILL QUERY {id} failed: {error}");
                false
            }
            Err(_) => {
                debug!("[MySqlClient] KILL QUERY {id} timed out");
                false
            }
        }
    }

    /// Run `sql` on the session's connection and return its rows.
    pub(crate) async fn execute(
        self: &Arc<Self>,
        sql: &str,
        kind: Kind,
    ) -> Result<Vec<MySqlRow>, DatabaseError> {
        let mut session = self.inner.lock().await;
        // `USE x` on a lost connection opens it on x straight away
        let target = (kind == Kind::User)
            .then(|| statement_effect(sql).use_target)
            .flatten();
        self.ensure_ready(&mut session, kind, target.as_deref())
            .await?;
        let server_limited = if kind == Kind::User {
            self.arm_server_limit(&mut session, sql).await?
        } else {
            false
        };
        let rows = self.run(&mut session, sql, server_limited).await?;
        if kind == Kind::User {
            self.track(&mut session, sql).await;
        }
        Ok(rows)
    }

    /// Internal queries of the client (metadata, version, …).
    pub(crate) async fn rows(self: &Arc<Self>, sql: &str) -> Result<Vec<MySqlRow>, DatabaseError> {
        self.execute(sql, Kind::Internal).await
    }

    /// The columns `sql` would return (prepared, not run); empty when the
    /// server cannot say.
    pub(crate) async fn describe(&self, sql: &str) -> Vec<String> {
        let mut guard = self.inner.lock().await;
        let session = &mut *guard;
        if self
            .ensure_ready(session, Kind::Internal, None)
            .await
            .is_err()
        {
            return Vec::new();
        }
        let Some(conn) = session.conn.as_mut() else {
            return Vec::new();
        };
        session.dirty = true;
        match tokio::time::timeout(PING_LIMIT, describe_columns(conn, sql)).await {
            Ok(Ok(columns)) => {
                session.dirty = false;
                columns
            }
            Ok(Err(error)) => {
                debug!("[MySqlClient] describe failed, no columns for the empty result: {error}");
                if connection_is_gone(&error) {
                    session.conn = None;
                } else {
                    session.dirty = false;
                }
                Vec::new()
            }
            Err(_) => {
                // a describe that does not answer leaves the connection unknown
                session.conn = None;
                Vec::new()
            }
        }
    }

    /// `\c database`: select it on the session's connection. A connection that
    /// is gone is replaced by one that opens on the new database, so a
    /// database that was dropped under the session can be left.
    pub(crate) async fn select_database(
        self: &Arc<Self>,
        database: &str,
    ) -> Result<(), DatabaseError> {
        let mut session = self.inner.lock().await;
        self.ensure_ready(&mut session, Kind::Internal, Some(database))
            .await?;
        let statement = format!("USE `{}`", database.replace('`', "``"));
        self.run(&mut session, &statement, false).await?;
        session.selected_database = database.to_string();
        Ok(())
    }

    /// Wait for a `KILL QUERY` on its way, then close the connection (bounded).
    pub(crate) async fn close(&self) {
        let pending = self.pending_kill.lock().ok().and_then(|mut s| s.take());
        if let Some(task) = pending {
            let _ = tokio::time::timeout(PENDING_KILL_LIMIT, task).await;
        }
        let mut session = self.inner.lock().await;
        if let Some(conn) = session.conn.take() {
            self.connection_id.store(0, Ordering::Relaxed);
            let _ = tokio::time::timeout(CLOSE_LIMIT, conn.close()).await;
        }
    }

    /// Whether the held connection still answers (replacing it if it does not).
    pub(crate) async fn is_connected(self: &Arc<Self>) -> bool {
        self.execute("SELECT 1", Kind::Internal).await.is_ok()
    }

    /// Set the server-side time limit for the SELECT about to run to the
    /// process-wide query timeout (`--timeout`), once per change and again on
    /// every new connection. The server then stops the statement itself
    /// (error 3024/1969, a timeout) instead of the client giving up on one
    /// that keeps running. A server that accepts neither variable keeps the
    /// client-side limit only. A broker-set limit is left alone. Returns
    /// whether the statement carries a server-side limit.
    async fn arm_server_limit(
        &self,
        session: &mut Session,
        sql: &str,
    ) -> Result<bool, DatabaseError> {
        if self.config.broker_timeout_secs.is_some() || !is_server_limited_statement(sql) {
            return Ok(false);
        }
        let wanted = query_timeout().map_or(0, |limit| limit.as_secs());
        let mut flavour = session.server_limit;
        if flavour == ServerLimit::None {
            return Ok(false);
        }
        if session.limit_secs == wanted || (wanted == 0 && flavour == ServerLimit::Unknown) {
            return Ok(flavour != ServerLimit::Unknown && session.limit_secs != 0);
        }
        let Some(conn) = session.conn.as_mut() else {
            return Ok(false);
        };
        // each SET is a round trip whose answer must be read
        session.dirty = true;
        let outcome: Result<ServerLimit, sqlx::Error> = async {
            if matches!(flavour, ServerLimit::Unknown | ServerLimit::MySql)
                && try_set(conn, "max_execution_time", wanted.saturating_mul(1000)).await?
            {
                return Ok(ServerLimit::MySql);
            }
            if matches!(flavour, ServerLimit::Unknown | ServerLimit::MariaDb)
                && try_set(conn, "max_statement_time", wanted).await?
            {
                return Ok(ServerLimit::MariaDb);
            }
            Ok(ServerLimit::None)
        }
        .await;
        match outcome {
            Ok(found) => {
                session.dirty = false;
                flavour = found;
            }
            Err(error) => {
                // the connection broke under the setting: nothing was run
                session.conn = None;
                self.connection_id.store(0, Ordering::Relaxed);
                return Err(DatabaseError::ConnectionError(format!(
                    "the connection to the server was lost: {error}"
                )));
            }
        }
        session.server_limit = flavour;
        if flavour != ServerLimit::None {
            session.limit_secs = wanted;
        }
        Ok(flavour != ServerLimit::None && wanted != 0)
    }

    /// Run one statement on the held connection (step 5), watching Ctrl-C and
    /// the query limit.
    async fn run(
        self: &Arc<Self>,
        session: &mut Session,
        sql: &str,
        server_limited: bool,
    ) -> Result<Vec<MySqlRow>, DatabaseError> {
        let id = session.connection_id;
        let Some(conn) = session.conn.as_mut() else {
            return Err(DatabaseError::ConnectionError(
                "the session has no connection".to_string(),
            ));
        };
        session.dirty = true;
        let guard = StatementGuard {
            handle: self.clone(),
            armed: true,
        };
        let interrupt = interrupt_flag();
        let limit = query_timeout();
        let deadline = limit.map(|limit| {
            tokio::time::Instant::now()
                + limit
                + if server_limited {
                    SERVER_LIMIT_SLACK
                } else {
                    Duration::ZERO
                }
        });
        let mut reason: Option<Reason> = None;
        let outcome = {
            let statement = fetch_all_any_protocol(conn, sql);
            tokio::pin!(statement);
            let mut grace: Option<tokio::time::Instant> = None;
            loop {
                tokio::select! {
                    result = &mut statement => break Outcome::Done(result),
                    _ = tokio::time::sleep(Duration::from_millis(100)) => {
                        let now = tokio::time::Instant::now();
                        if let Some(until) = grace {
                            if now >= until {
                                break Outcome::Abandoned;
                            }
                            continue;
                        }
                        let interrupted = interrupt.load(Ordering::Relaxed);
                        let timed_out = deadline.is_some_and(|d| now >= d);
                        if interrupted || timed_out {
                            reason = Some(if interrupted {
                                Reason::Interrupted
                            } else {
                                Reason::TimedOut(limit.unwrap_or_default())
                            });
                            self.kill_query(id).await;
                            grace = Some(tokio::time::Instant::now() + CANCEL_GRACE);
                        }
                    }
                }
            }
        };
        guard.finish();

        let cancelled = |reason: Reason, detail: &str| match reason {
            Reason::Interrupted => DatabaseError::QueryError(format!("Query cancelled{detail}")),
            Reason::TimedOut(limit) => DatabaseError::Timeout(format!(
                "query timed out after {}s and was stopped{detail}",
                limit.as_secs()
            )),
        };
        match outcome {
            Outcome::Done(Ok(rows)) => {
                session.dirty = false;
                Ok(rows)
            }
            Outcome::Done(Err(error)) => {
                if connection_is_gone(&error) {
                    // the next statement replaces it (and says so if a
                    // transaction was open)
                    session.conn = None;
                    self.connection_id.store(0, Ordering::Relaxed);
                } else {
                    session.dirty = false;
                }
                let number = error_number(&error);
                if is_server_timeout(&error) {
                    return Err(DatabaseError::Timeout(format!(
                        "query timed out after {}s and was stopped by the server",
                        limit.map_or(0, |limit| limit.as_secs())
                    )));
                }
                if let Some(reason) = reason
                    && (number == Some(QUERY_INTERRUPTED) || connection_is_gone(&error))
                {
                    return Err(cancelled(reason, ""));
                }
                if connection_is_gone(&error) {
                    return Err(DatabaseError::QueryError(format!(
                        "the connection to the server was lost during the statement (it may or may not have run): {error}"
                    )));
                }
                Err(db_err(error))
            }
            Outcome::Abandoned => {
                session.conn = None;
                self.connection_id.store(0, Ordering::Relaxed);
                Err(cancelled(
                    reason.unwrap_or(Reason::Interrupted),
                    "; the server did not answer and the connection was dropped",
                ))
            }
        }
    }

    /// Bookkeeping after a user statement succeeded: transactions, `autocommit`
    /// and the selected database.
    async fn track(self: &Arc<Self>, session: &mut Session, sql: &str) {
        let effect = statement_effect(sql);
        if let Some(open) = effect.transaction {
            session.in_transaction = open;
        }
        if let Some(on) = effect.autocommit {
            session.autocommit_off = !on;
        }
        if effect.use_database {
            // which database the server says is selected now; if it cannot
            // say (the connection died between the two), the connection is
            // dropped and the next statement opens one on the name `USE` got
            let selected = match self.run(session, "SELECT DATABASE()", false).await {
                Ok(rows) => rows.first().and_then(|row| {
                    use sqlx::Row;
                    row.try_get::<Option<String>, _>(0).ok().flatten()
                }),
                Err(_) => None,
            };
            match selected {
                Some(name) => session.selected_database = name,
                None => {
                    session.conn = None;
                    self.connection_id.store(0, Ordering::Relaxed);
                    if let Some(name) = effect.use_target {
                        session.selected_database = name;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    #[rstest]
    #[case("BEGIN", Some(true), None)]
    #[case("start transaction read only", Some(true), None)]
    #[case("COMMIT", Some(false), None)]
    #[case("ROLLBACK", Some(false), None)]
    #[case("ROLLBACK TO SAVEPOINT s", None, None)]
    #[case("SET autocommit=0", None, Some(false))]
    #[case("set session autocommit = OFF", None, Some(false))]
    #[case("SET @@autocommit=0", None, Some(false))]
    #[case("SET @@session.autocommit = false", None, Some(false))]
    #[case("SET @a = 1, autocommit = 0", None, Some(false))]
    #[case("SET autocommit=1", Some(false), Some(true))]
    #[case("SET @x = 1", None, None)]
    #[case("CREATE TABLE t (a int)", Some(false), None)]
    #[case("alter table t add b int", Some(false), None)]
    #[case("DROP TABLE t", Some(false), None)]
    #[case("TRUNCATE t", Some(false), None)]
    #[case("CREATE TEMPORARY TABLE t (a int)", None, None)]
    #[case("DROP TEMPORARY TABLE t", None, None)]
    #[case("INSERT INTO t VALUES (1)", None, None)]
    #[case("SELECT 'commit'", None, None)]
    #[case("# a comment\nBEGIN", Some(true), None)]
    #[case("-- a comment\nSTART TRANSACTION", Some(true), None)]
    #[case("/* a comment */ BEGIN", Some(true), None)]
    #[case("/*!50000 START TRANSACTION */", Some(true), None)]
    #[case("/*!40101 SET autocommit = 0 */", None, Some(false))]
    #[case("COMMIT AND CHAIN", Some(true), None)]
    #[case("ROLLBACK WORK AND CHAIN", Some(true), None)]
    #[case("COMMIT AND NO CHAIN", Some(false), None)]
    #[case("COMMIT /* and chain */", Some(false), None)]
    #[case("SET autocommit='OFF'", None, Some(false))]
    #[case("SET autocommit = \"off\"", None, Some(false))]
    #[case("SET autocommit := 0", None, Some(false))]
    #[case("SET autocommit='0'", None, Some(false))]
    #[case("SET autocommit='ON'", Some(false), Some(true))]
    #[case("SET @a = 'autocommit = 0'", None, None)]
    #[case("SET @a = 1 # autocommit = 0", None, None)]
    #[case("SELECT 1 -- BEGIN", None, None)]
    #[case("SELECT '# x', 1 /* COMMIT */", None, None)]
    fn what_a_statement_does_to_the_transaction(
        #[case] sql: &str,
        #[case] transaction: Option<bool>,
        #[case] autocommit: Option<bool>,
    ) {
        let effect = statement_effect(sql);
        assert_eq!(effect.transaction, transaction, "{sql}");
        assert_eq!(effect.autocommit, autocommit, "{sql}");
    }

    #[test]
    fn use_is_noticed() {
        assert!(statement_effect("use `other`").use_database);
        assert!(!statement_effect("select 'use x'").use_database);
    }

    #[rstest]
    #[case("use other", Some("other"))]
    #[case("USE `we``ird`;", Some("we`ird"))]
    #[case("# c\nuse   Shop ;", Some("Shop"))]
    #[case("use", None)]
    fn use_names_its_database(#[case] sql: &str, #[case] target: Option<&str>) {
        assert_eq!(statement_effect(sql).use_target.as_deref(), target, "{sql}");
    }

    #[test]
    fn only_a_select_carries_the_server_time_limit() {
        for (sql, expected) in [
            ("SELECT 1", true),
            ("  -- c\n with x as (select 1) select * from x", true),
            ("# a comment\nSELECT 1", true),
            ("(SELECT 1)", true),
            ("INSERT INTO t VALUES (1)", false),
            ("BEGIN", false),
            ("SHOW TABLES", false),
            ("", false),
        ] {
            assert_eq!(is_server_limited_statement(sql), expected, "{sql}");
        }
    }
}
