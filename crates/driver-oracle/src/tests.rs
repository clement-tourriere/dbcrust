//! Offline tests with a fake [`Backend`], and live tests that run when
//! `ORACLE_URL` names a server (they create and drop their own objects, so
//! give them a disposable user). The wire protocol side is in `peer_tests`.

use crate::backend::{
    Backend, Cells, Connector, Failure, FailureKind, Interrupt, Limits, Opened, Outcome,
};
use crate::conn::{Session, Settings};
use crate::metadata::{column_type, listed_name};
use crate::target::Target;
use crate::transaction::{Control, TransactionState, Transactions, control};
use crate::{OracleClient, created_unit, limits, sqlplus_hint, thin, value};
use dbcrust_core::database::{
    ConnectionInfo, DatabaseClient, DatabaseError, ResultRequest, set_thread_interrupt_flag,
};
use rstest::rstest;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn info(url: &str) -> ConnectionInfo {
    ConnectionInfo::parse_url(url).expect("url")
}

const URL: &str = "oracle://scott:tiger@db.example.com/sales-prod";

// ---------------------------------------------------------------- the target

#[rstest]
#[case(
    URL,
    "(DESCRIPTION=(ADDRESS=(PROTOCOL=TCP)(HOST=db.example.com)(PORT=1521))(CONNECT_DATA=(SERVICE_NAME=sales-prod)))"
)]
#[case(
    "oracle://scott:tiger@10.0.0.1:1600/?sid=ORCL",
    "(DESCRIPTION=(ADDRESS=(PROTOCOL=TCP)(HOST=10.0.0.1)(PORT=1600))(CONNECT_DATA=(SID=ORCL)))"
)]
#[case(
    "oracle+tcps://scott:tiger@[::1]/FREEPDB1",
    "(DESCRIPTION=(ADDRESS=(PROTOCOL=TCPS)(HOST=::1)(PORT=2484))(CONNECT_DATA=(SERVICE_NAME=FREEPDB1)))"
)]
fn a_url_becomes_a_full_descriptor(#[case] url: &str, #[case] descriptor: &str) {
    let target = Target::from_info(&info(url)).expect("target");
    assert_eq!(target.descriptor(), descriptor);
}

/// A `ConnectionInfo` can be built without the URL parser: nothing that means
/// something in a descriptor gets through.
#[rstest]
#[case::parenthesis("db)(PORT=1", "XE")]
#[case::equals("db=x", "XE")]
#[case::space("db x", "XE")]
#[case::non_ascii("dbé", "XE")]
#[case::empty_host("", "XE")]
#[case::service_parenthesis("db", "XE)(SERVER=DEDICATED")]
#[case::service_non_ascii("db", "vént")]
#[case::service_empty("db", "")]
fn hostile_parts_are_refused(#[case] host: &str, #[case] service: &str) {
    let mut info = info(URL);
    info.host = Some(host.to_string());
    info.database = Some(service.to_string());
    assert!(Target::from_info(&info).is_err(), "{host:?} {service:?}");
}

#[rstest]
#[case("oracle://db/XE", "user name")]
#[case("oracle://scott@db/XE", "password")]
fn credentials_are_required(#[case] url: &str, #[case] message: &str) {
    let error = Target::from_info(&info(url)).expect_err("refused");
    assert!(error.to_string().contains(message), "{error}");
}

#[test]
fn options_and_debug_output() {
    let target = Target::from_info(&info(&format!(
        "{URL}?connect_timeout=5&max_rows=0&autocommit=false"
    )))
    .expect("target");
    assert_eq!(target.connect_timeout, Duration::from_secs(5));
    assert_eq!(target.max_rows, 0);
    assert!(!target.autocommit);
    assert!(!format!("{target:?}").contains("tiger"));
}

// -------------------------------------------------------------- transactions

#[rstest]
#[case("commit", Control::Commit)]
#[case("ROLLBACK WORK", Control::Rollback)]
#[case("rollback to savepoint a", Control::Partial)]
#[case("rollback work to a", Control::Partial)]
#[case("savepoint a", Control::Begin)]
#[case("set transaction isolation level serializable", Control::Begin)]
#[case("set role none", Control::Harmless)]
#[case("alter session set nls_language = 'French'", Control::Harmless)]
#[case("alter table t add c number", Control::Ddl)]
#[case("alter system switch logfile", Control::Harmless)]
#[case("ALTER SYSTEM SET ENCRYPTION KEY IDENTIFIED BY \"k\"", Control::Ddl)]
#[case("-- x\n truncate table t", Control::Ddl)]
#[case("(select 1 from dual)", Control::Harmless)]
#[case("with a as (select 1 from dual) select * from a", Control::Harmless)]
#[case("insert into t values (1)", Control::Change)]
#[case("begin p; end;", Control::Change)]
fn statements_and_their_transaction(#[case] sql: &str, #[case] expected: Control) {
    assert_eq!(control(sql), expected);
}

/// What the fake server saw, and how it answers: a statement that contains
/// `fail` fails, `lost` loses the session, `slow` runs until it is
/// interrupted, `busy` ignores the interrupt for a moment and succeeds, `stuck` ignores the interrupt, `then-cancel` succeeds after
/// the caller gave up, `norollback` makes every later rollback lose the
/// session, and `current_schema` changes the schema.
#[derive(Clone, Default)]
struct Fake {
    log: Arc<Mutex<Vec<String>>>,
    interrupted: Arc<AtomicBool>,
    connections: Arc<Mutex<usize>>,
    /// Makes `connect` sleep this long
    connect_delay: Duration,
    /// Makes the current schema query sleep this long
    schema_delay: Duration,
    schema: Arc<Mutex<String>>,
    /// How and how slowly `commit` answers; only the first one fails
    commit_fails: Option<FailureKind>,
    commit_delay: Duration,
    commits: Arc<Mutex<usize>>,
    rollback_broken: Arc<AtomicBool>,
    /// Answer catalog queries, and keep the parameters of the key lookup
    catalog: bool,
    key_lookups: Arc<Mutex<Vec<Vec<String>>>>,
    /// `owner.name` of every object looked up
    lookups: Arc<Mutex<Vec<String>>>,
    /// The current schema query never answers until it is interrupted
    schema_hangs: bool,
}

/// One constraint row as `all_constraints` gives it.
fn constraint(name: &str, kind: &str, condition: &str) -> Cells {
    let reference = |value: &str| (kind == "R").then(|| value.to_string());
    [
        Some("APP_A".to_string()),
        Some("ORDERS".to_string()),
        Some(name.to_string()),
        Some(kind.to_string()),
        Some("COUNTRY_ID".to_string()),
        None,
        reference("NO ACTION"),
        reference("SHARED"),
        reference("COUNTRIES"),
        reference("PK_COUNTRIES"),
        Some(condition.to_string()),
    ]
    .to_vec()
}

impl Fake {
    fn log(&self) -> Vec<String> {
        std::mem::take(&mut *self.log.lock().expect("log"))
    }

    fn record(&self, entry: &str) {
        self.log.lock().expect("log").push(entry.to_string());
    }

    fn connections(&self) -> usize {
        *self.connections.lock().expect("count")
    }

    fn connector(&self) -> Connector {
        let fake = self.clone();
        Arc::new(move || {
            std::thread::sleep(fake.connect_delay);
            *fake.connections.lock().expect("count") += 1;
            // a new session is back on the login schema
            *fake.schema.lock().expect("schema") = "SCOTT".to_string();
            fake.rollback_broken.store(false, Ordering::SeqCst);
            Ok(Opened {
                backend: Box::new(fake.clone()),
                interrupt: Arc::new(fake.clone()),
                server_version: "23.0.0.0.0".to_string(),
            })
        })
    }

    async fn session(&self, autocommit: bool, read_only: bool) -> Session {
        Session::open(self.connector(), settings(autocommit, read_only))
            .await
            .expect("session")
    }
}

fn settings(autocommit: bool, read_only: bool) -> Settings {
    Settings {
        place: "db:1521/XE".to_string(),
        autocommit,
        read_only,
        connect_timeout: Duration::from_secs(5),
        hardened_timeout: None,
        interrupt_grace: Duration::from_millis(200),
    }
}

impl Interrupt for Fake {
    fn interrupt(&self, _grace: Duration) {
        self.interrupted.store(true, Ordering::SeqCst);
    }
}

impl Backend for Fake {
    fn statement(
        &mut self,
        sql: &str,
        limits: Limits,
        cancel: &AtomicBool,
    ) -> Result<Outcome, Failure> {
        self.record(sql);
        if sql.contains("norollback") {
            self.rollback_broken.store(true, Ordering::SeqCst);
        }
        if sql.contains("then-cancel") {
            cancel.store(true, Ordering::SeqCst);
        }
        if let Some(schema) = sql.split("current_schema = ").nth(1) {
            *self.schema.lock().expect("schema") = schema.to_uppercase();
        }
        if sql.contains("slow") {
            let start = Instant::now();
            while !self.interrupted.load(Ordering::SeqCst) {
                assert!(
                    start.elapsed() < Duration::from_secs(10),
                    "never interrupted"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            return Err(if sql.contains("lost") {
                Failure::lost("ORA-03113: end-of-file on communication channel")
            } else {
                Failure::interrupted()
            });
        }
        if sql.contains("stuck") {
            std::thread::sleep(Duration::from_millis(900));
        }
        if sql.contains("busy") {
            std::thread::sleep(Duration::from_millis(250));
        }
        if sql.contains("lost") {
            return Err(Failure::lost(
                "ORA-03113: end-of-file on communication channel",
            ));
        }
        if sql.contains("interrupted") {
            return Err(Failure::interrupted());
        }
        if sql.contains("fail") {
            return Err(Failure::statement(
                "ORA-00942: table or view does not exist",
            ));
        }
        if sql.starts_with("select") {
            return Ok(Outcome {
                columns: vec!["N".to_string()],
                rows: vec![vec![Some(limits.rows.to_string())]],
                ..Outcome::default()
            });
        }
        Ok(Outcome {
            rows_affected: Some(1),
            ..Outcome::default()
        })
    }

    fn query(
        &mut self,
        sql: &str,
        params: &[String],
        _cancel: &AtomicBool,
    ) -> Result<Vec<Cells>, Failure> {
        if sql.contains("CURRENT_SCHEMA') FROM dual") {
            std::thread::sleep(self.schema_delay);
            if self.schema_hangs {
                while !self.interrupted.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(5));
                }
                return Err(Failure::interrupted());
            }
            let schema = self.schema.lock().expect("schema").clone();
            return Ok(vec![vec![Some(schema)]]);
        }
        if sql.contains("lost") {
            return Err(Failure::lost("ORA-03135: connection lost contact"));
        }
        if self.catalog {
            let one = |value: &str| Ok(vec![vec![Some(value.to_string())]]);
            if sql.starts_with("SELECT object_type FROM all_objects") {
                self.lookups.lock().expect("log").push(params.join("."));
                // there is no table spelled `emp`
                if params[1] == "emp" {
                    return Ok(Vec::new());
                }
                return one("TABLE");
            }
            if sql.contains("'FUNCTION', 'PROCEDURE'") && params[0] == "MySchema" {
                return one("DO_IT");
            }
            if sql.contains("FROM all_constraints c") && sql.contains("c.owner = :1") {
                return Ok(vec![
                    constraint("SYS_C01", "C", "\"ID\" IS NOT NULL"),
                    constraint("SYS_C02", "C", "a IS NOT NULL OR b IS NOT NULL"),
                    constraint("FK_COUNTRY", "R", ""),
                ]);
            }
            if sql.starts_with("SELECT column_name FROM all_cons_columns") {
                self.key_lookups.lock().expect("log").push(params.to_vec());
                return one("ID");
            }
        }
        Ok(Vec::new())
    }

    fn parse(&mut self, sql: &str) -> Result<(), Failure> {
        self.record(&format!("parse {sql}"));
        Ok(())
    }

    fn execute(&mut self, sql: &str) -> Result<(), Failure> {
        self.record(sql);
        Ok(())
    }

    fn commit(&mut self) -> Result<(), Failure> {
        self.record("<commit>");
        std::thread::sleep(self.commit_delay);
        let first = {
            let mut commits = self.commits.lock().expect("count");
            *commits += 1;
            *commits == 1
        };
        match self.commit_fails.filter(|_| first) {
            Some(kind) => Err(Failure {
                message: "the commit failed".to_string(),
                kind,
                in_doubt: false,
            }),
            None => Ok(()),
        }
    }

    fn rollback(&mut self) -> Result<(), Failure> {
        self.record("<rollback>");
        if self.rollback_broken.load(Ordering::SeqCst) {
            return Err(Failure::lost("ORA-03113"));
        }
        Ok(())
    }

    fn reset_interrupt(&mut self) {
        self.interrupted.store(false, Ordering::SeqCst);
    }

    fn close(&mut self) {
        self.record("<close>");
    }
}

const NO_LIMITS: Limits = Limits {
    rows: 0,
    report_cut: false,
    lob_bytes: 1024,
};

/// Run `script` and return what reached the server.
fn replay(autocommit: bool, read_only: bool, script: &[&str]) -> (Vec<String>, bool) {
    let mut fake = Fake::default();
    let mut transactions = Transactions::new(autocommit, read_only, Arc::default());
    for sql in script {
        let _ = transactions.run(&mut fake, sql, NO_LIMITS, &AtomicBool::new(false));
    }
    let log = fake.log();
    let lost = transactions.close(&mut fake);
    (log, lost)
}

/// Run one statement and return its error with what reached the server.
fn failed(fake: &mut Fake, autocommit: bool, read_only: bool, sql: &str) -> (Failure, Vec<String>) {
    let mut transactions = Transactions::new(autocommit, read_only, Arc::default());
    let failure = transactions
        .run(fake, sql, NO_LIMITS, &AtomicBool::new(false))
        .expect_err(sql);
    (failure, fake.log())
}

#[test]
fn every_statement_is_committed() {
    let (log, lost) = replay(true, false, &["insert a", "select 1", "update fail"]);
    assert_eq!(
        log,
        [
            "insert a",
            "<commit>",
            "select 1",
            "<commit>",
            "update fail",
            "<rollback>"
        ]
    );
    assert!(!lost);
}

#[test]
fn a_savepoint_or_set_transaction_holds_the_commit_back() {
    let (log, _) = replay(
        true,
        false,
        &[
            "savepoint a",
            "insert a",
            "update fail",
            "rollback to a",
            "commit",
            "insert b",
        ],
    );
    assert_eq!(
        log,
        [
            "savepoint a",
            "insert a",
            "update fail",
            "rollback to a",
            "commit",
            "<commit>",
            "insert b",
            "<commit>"
        ]
    );
    let (_, lost) = replay(true, false, &["set transaction name 'x'", "insert a"]);
    assert!(lost, "an unfinished transaction is reported");
}

#[test]
fn without_autocommit_the_user_commits() {
    let (log, lost) = replay(false, false, &["insert a"]);
    assert_eq!(log, ["insert a"]);
    assert!(lost);
    for end in ["commit", "rollback", "create table t (a number)"] {
        let (_, lost) = replay(false, false, &["insert a", end]);
        assert!(!lost, "{end}");
    }
    let (_, lost) = replay(false, false, &["select 1"]);
    assert!(!lost);
}

#[test]
fn read_only_runs_each_statement_in_a_read_only_transaction() {
    let (log, _) = replay(true, true, &["select 1", "select fail"]);
    let wrapped = |sql| ["<rollback>", "SET TRANSACTION READ ONLY", sql, "<rollback>"];
    assert_eq!(log, [wrapped("select 1"), wrapped("select fail")].concat());
}

#[test]
fn a_cancelled_statement_is_not_committed() {
    // already cancelled: nothing is sent at all
    let mut fake = Fake::default();
    let mut transactions = Transactions::new(true, false, Arc::default());
    let failure = transactions
        .run(&mut fake, "insert a", NO_LIMITS, &AtomicBool::new(true))
        .expect_err("cancelled");
    assert_eq!(failure.kind, FailureKind::Interrupted);
    assert!(fake.log().is_empty());

    // cancelled while it ran: rolled back, never committed
    let (failure, log) = failed(&mut fake, true, false, "insert then-cancel");
    assert_eq!(failure.kind, FailureKind::Interrupted);
    assert_eq!(log, ["insert then-cancel", "<rollback>"]);
}

#[rstest]
#[case::interrupted(FailureKind::Interrupted)]
#[case::lost(FailureKind::Lost)]
fn a_commit_without_an_answer_ends_the_session(#[case] kind: FailureKind) {
    let mut fake = Fake {
        commit_fails: Some(kind),
        ..Fake::default()
    };
    let (failure, log) = failed(&mut fake, true, false, "insert a");
    assert_eq!(failure.kind, FailureKind::Lost);
    assert!(failure.message.contains("not confirmed"), "{failure:?}");
    assert_eq!(log, ["insert a", "<commit>"]);
}

#[test]
fn a_commit_the_server_refuses_is_rolled_back() {
    let mut fake = Fake {
        commit_fails: Some(FailureKind::Statement),
        ..Fake::default()
    };
    let (failure, log) = failed(&mut fake, true, false, "insert a");
    assert_eq!(failure.kind, FailureKind::Statement);
    assert_eq!(log, ["insert a", "<commit>", "<rollback>"]);
}

#[rstest]
#[case::interrupted("commit interrupted")]
#[case::lost("commit lost")]
fn a_commit_of_the_users_without_an_answer_is_in_doubt(#[case] sql: &str) {
    let (failure, _) = failed(&mut Fake::default(), false, false, sql);
    assert_eq!(failure.kind, FailureKind::Lost);
    assert!(failure.in_doubt, "{failure:?}");
    assert!(failure.message.contains("not confirmed"), "{failure:?}");
}

/// Oracle commits the open changes before it runs DDL: losing the answer
/// leaves their fate unknown.
#[test]
fn ddl_without_an_answer_is_in_doubt_when_changes_were_open() {
    let mut fake = Fake::default();
    let mut transactions = Transactions::new(false, false, Arc::default());
    let cancel = AtomicBool::new(false);
    transactions
        .run(&mut fake, "insert a", NO_LIMITS, &cancel)
        .expect("insert");
    let failure = transactions
        .run(&mut fake, "create table lost", NO_LIMITS, &cancel)
        .expect_err("lost");
    assert!(failure.in_doubt, "{failure:?}");
    // with nothing open there is nothing of the user's to doubt
    let (failure, _) = failed(&mut Fake::default(), true, false, "create table lost");
    assert!(!failure.in_doubt, "{failure:?}");
}

#[test]
fn alter_system_commits_nothing() {
    let (log, lost) = replay(
        true,
        false,
        &["savepoint a", "insert a", "alter system switch logfile"],
    );
    assert_eq!(
        log,
        ["savepoint a", "insert a", "alter system switch logfile"]
    );
    assert!(lost, "the changes are still open");
}

#[rstest]
#[case::autocommit(false)]
#[case::read_only(true)]
fn a_failed_rollback_ends_the_session(#[case] read_only: bool) {
    let (failure, _) = failed(
        &mut Fake::default(),
        true,
        read_only,
        "select fail norollback",
    );
    assert_eq!(failure.kind, FailureKind::Lost);
    assert!(failure.message.contains("ORA-00942"), "{failure:?}");
    assert!(failure.message.contains("rollback failed"), "{failure:?}");
}

#[rstest]
#[case::savepoint(true, &["savepoint a", "insert a", "create tabel fail"])]
#[case::manual(false, &["insert a", "create tabel fail"])]
fn failed_ddl_keeps_the_transaction(#[case] autocommit: bool, #[case] script: &[&str]) {
    let (log, lost) = replay(autocommit, false, script);
    assert_eq!(log, script, "no rollback and no commit");
    assert!(lost, "the open transaction is still reported");

    let mut fake = Fake::default();
    let mut transactions = Transactions::new(autocommit, false, Arc::default());
    let cancel = AtomicBool::new(false);
    for sql in &script[..script.len() - 1] {
        transactions
            .run(&mut fake, sql, NO_LIMITS, &cancel)
            .expect(sql);
    }
    let failure = transactions
        .run(&mut fake, script[script.len() - 1], NO_LIMITS, &cancel)
        .expect_err("a typo");
    assert!(failure.message.contains("left open"), "{failure:?}");
}

#[test]
fn the_open_transaction_is_published() {
    let state = Arc::new(TransactionState::default());
    let mut transactions = Transactions::new(true, false, state.clone());
    let mut fake = Fake::default();
    for (sql, open) in [
        ("insert a", false),
        ("savepoint a", true),
        ("commit", false),
    ] {
        transactions
            .run(&mut fake, sql, NO_LIMITS, &AtomicBool::new(false))
            .expect(sql);
        assert_eq!(state.open.load(Ordering::SeqCst), open, "{sql}");
    }
}

// ------------------------------------------------------------------- session

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
}

#[test]
fn a_timeout_interrupts_and_keeps_the_session() {
    runtime().block_on(async {
        let fake = Fake::default();
        let mut settings = settings(true, false);
        settings.hardened_timeout = Some(Duration::from_millis(100));
        let session = Session::open(fake.connector(), settings)
            .await
            .expect("session");
        let error = session
            .run("select slow", NO_LIMITS)
            .await
            .expect_err("slow");
        assert!(matches!(error, DatabaseError::Timeout(_)), "{error}");
        session.run("select 1", NO_LIMITS).await.expect("reused");
        assert_eq!(fake.connections(), 1);
    });
}

#[test]
fn ctrl_c_interrupts_and_keeps_the_session() {
    let flag = Arc::new(AtomicBool::new(false));
    set_thread_interrupt_flag(Some(flag.clone()));
    runtime().block_on(async {
        let fake = Fake::default();
        let session = fake.session(true, false).await;
        let trigger = flag.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            trigger.store(true, Ordering::Relaxed);
        });
        let error = session
            .run("select slow", NO_LIMITS)
            .await
            .expect_err("slow");
        assert!(error.to_string().ends_with("query interrupted"), "{error}");
        flag.store(false, Ordering::Relaxed);
        session.run("select 1", NO_LIMITS).await.expect("reused");
        assert_eq!(fake.connections(), 1);
    });
    set_thread_interrupt_flag(None);
}

#[test]
fn a_server_that_does_not_answer_is_left_and_the_next_statement_reconnects() {
    runtime().block_on(async {
        let fake = Fake::default();
        let mut settings = settings(true, false);
        settings.hardened_timeout = Some(Duration::from_millis(100));
        let session = Session::open(fake.connector(), settings)
            .await
            .expect("session");
        let error = session
            .run("select stuck", NO_LIMITS)
            .await
            .expect_err("stuck");
        assert!(error.to_string().contains("session was closed"), "{error}");
        session
            .run("select 1", NO_LIMITS)
            .await
            .expect("new session");
        assert_eq!(fake.connections(), 2);
    });
}

#[test]
fn a_dropped_request_is_interrupted() {
    runtime().block_on(async {
        let fake = Fake::default();
        let session = fake.session(true, false).await;
        let dropped = tokio::time::timeout(
            Duration::from_millis(50),
            session.run("select slow", NO_LIMITS),
        )
        .await;
        assert!(dropped.is_err());
        session
            .run("select 1", NO_LIMITS)
            .await
            .expect("free again");
    });
}

#[tokio::test]
async fn a_lost_session_reconnects_and_a_closed_one_does_not() {
    let fake = Fake::default();
    let session = fake.session(true, false).await;
    let error = session
        .run("select lost", NO_LIMITS)
        .await
        .expect_err("lost");
    assert!(
        matches!(error, DatabaseError::ConnectionError(_)),
        "{error}"
    );
    session
        .run("select 1", NO_LIMITS)
        .await
        .expect("reconnected");
    assert_eq!(fake.connections(), 2);
    fake.log();
    session.close().await;
    assert_eq!(fake.log(), ["<rollback>", "<close>"]);
    assert!(session.run("select 1", NO_LIMITS).await.is_err());
    assert_eq!(fake.connections(), 2);
}

#[test]
fn a_commit_that_never_answers_is_reported_as_unknown() {
    runtime().block_on(async {
        let fake = Fake {
            commit_delay: Duration::from_millis(900),
            ..Fake::default()
        };
        let mut settings = settings(true, false);
        settings.hardened_timeout = Some(Duration::from_millis(100));
        let session = Session::open(fake.connector(), settings)
            .await
            .expect("session");
        let error = session
            .run("insert a", NO_LIMITS)
            .await
            .expect_err("no answer");
        assert!(error.to_string().contains("not confirmed"), "{error}");
    });
}

/// The future is dropped, and the statement loses the session while it stops.
#[tokio::test]
async fn a_dropped_request_that_loses_the_session_reconnects() {
    let fake = Fake::default();
    let session = fake.session(true, false).await;
    let dropped = tokio::time::timeout(
        Duration::from_millis(50),
        session.run("select slow lost", NO_LIMITS),
    )
    .await;
    assert!(dropped.is_err());
    session
        .run("select 1", NO_LIMITS)
        .await
        .expect("new session");
    assert_eq!(fake.connections(), 2);
}

#[tokio::test]
async fn a_request_that_never_stops_is_not_queued_behind() {
    let fake = Fake::default();
    let session = fake.session(true, false).await;
    let dropped = tokio::time::timeout(
        Duration::from_millis(50),
        session.run("select stuck", NO_LIMITS),
    )
    .await;
    assert!(dropped.is_err());
    session
        .run("insert b", NO_LIMITS)
        .await
        .expect("new session");
    assert_eq!(fake.connections(), 2);
}

/// The loss was seen by a catalog query or by nobody: the next statement does
/// not silently run outside the transaction.
#[rstest]
#[case::catalog_query(false)]
#[case::dropped_request(true)]
#[tokio::test]
async fn a_lost_transaction_is_told_before_anything_runs(#[case] dropped: bool) {
    let fake = Fake::default();
    let session = fake.session(false, false).await;
    session.run("insert a", NO_LIMITS).await.expect("insert");
    if dropped {
        let gone = tokio::time::timeout(
            Duration::from_millis(50),
            session.run("select slow lost", NO_LIMITS),
        )
        .await;
        assert!(gone.is_err());
        // a catalog query reconnects, and leaves the news for the user
        session.query("SELECT lost?", &[]).await.ok();
    } else {
        session.query("SELECT lost", &[]).await.expect_err("lost");
    }
    fake.log();
    let error = session
        .run("insert b", NO_LIMITS)
        .await
        .expect_err("told first");
    assert!(error.to_string().contains("rolled back"), "{error}");
    assert!(!fake.log().contains(&"insert b".to_string()));
    session.run("insert b", NO_LIMITS).await.expect("then runs");
}

#[tokio::test]
async fn the_current_schema_follows_the_session() {
    let fake = Fake::default();
    let client = client(&fake, URL).await;
    let schema = || async {
        let info = client.get_server_info().await.expect("info");
        info.additional_info["current_schema"].clone()
    };
    assert_eq!(schema().await, "SCOTT");
    client
        .execute_query("-- switch\nalter /* it */ session set current_schema = hr")
        .await
        .expect("alter");
    assert_eq!(schema().await, "HR");
    client.execute_query("select lost").await.expect_err("lost");
    // before anything reconnects
    assert_eq!(schema().await, "SCOTT");
}

/// The first thing after a lost session is a catalog command: it means the
/// schema of the new one.
#[rstest]
#[case::foreground(false)]
#[case::dropped_request(true)]
#[tokio::test]
async fn catalog_commands_after_a_loss_use_the_new_schema(#[case] dropped: bool) {
    let fake = Fake {
        catalog: true,
        ..Fake::default()
    };
    let client = client(&fake, URL).await;
    client
        .execute_query("alter session set current_schema = hr")
        .await
        .expect("alter");
    if dropped {
        let gone = tokio::time::timeout(
            Duration::from_millis(50),
            client.execute_query("select slow lost"),
        )
        .await;
        assert!(gone.is_err());
    } else {
        client.execute_query("select lost").await.expect_err("lost");
    }
    client
        .get_metadata_provider()
        .get_columns("EMP", None)
        .await
        .expect("columns");
    assert_eq!(fake.lookups.lock().expect("log")[0], "SCOTT.EMP");
}

/// A quoted name means that spelling: no other table takes its place.
#[tokio::test]
async fn a_table_is_looked_up_as_it_is_named() {
    let fake = Fake {
        catalog: true,
        ..Fake::default()
    };
    let client = client(&fake, URL).await;
    let provider = client.get_metadata_provider();
    let error = provider
        .get_table_details("emp", None)
        .await
        .expect_err("there is only EMP");
    assert!(error.to_string().contains("does not exist"), "{error}");
    assert!(provider.get_columns("emp", Some("hr")).await.is_err());
    assert_eq!(
        *fake.lookups.lock().expect("log"),
        ["SCOTT.emp", "PUBLIC.emp", "hr.emp"]
    );
}

#[rstest]
#[case::mle("CREATE OR REPLACE MLE MODULE m LANGUAGE JAVASCRIPT AS export function foo(x) {}")]
#[case::java("CREATE JAVA SOURCE NAMED \"D\" AS public class D { static void type(){} }")]
fn a_module_is_not_a_unit_with_compile_errors(#[case] sql: &str) {
    assert_eq!(created_unit(sql), None);
}

#[rstest]
#[case("RENAME emp TO emp_old")]
#[case("purge recyclebin")]
#[case("FLASHBACK TABLE t TO BEFORE DROP")]
#[case("noaudit select table")]
#[case("<<label>> begin delete from t; end;")]
#[case("create table t (a number)")]
#[case("WITH FUNCTION f RETURN NUMBER IS BEGIN RETURN 1; END; SELECT f FROM dual")]
#[tokio::test]
async fn only_queries_and_dml_are_sent_to_be_checked(#[case] sql: &str) {
    let fake = Fake::default();
    let client = client(&fake, URL).await;
    let error = client.test_query(sql).await.expect_err(sql);
    assert!(error.to_string().contains("without running it"), "{error}");
    assert!(fake.log().is_empty(), "{sql} reached the server");
    client
        .test_query("-- ok\n(select 1 from dual)")
        .await
        .expect("query");
    client.test_query("update t set a = 1").await.expect("dml");
}

#[tokio::test]
async fn a_read_only_session_checks_reads_only() {
    let fake = Fake::default();
    let mut connection = info(URL);
    connection.options.insert(
        dbcrust_core::database::OPT_HARDEN_READ_ONLY.to_string(),
        "1".to_string(),
    );
    let target = Target::from_info(&connection).expect("target");
    let client = OracleClient::open(connection, target, fake.connector())
        .await
        .expect("client");
    fake.log();
    assert!(client.test_query("delete from t").await.is_err());
    assert!(fake.log().is_empty());
    client.test_query("select 1 from dual").await.expect("read");
}

#[tokio::test]
async fn connecting_includes_the_first_query() {
    let fake = Fake {
        schema_delay: Duration::from_millis(600),
        ..Fake::default()
    };
    let mut settings = settings(true, false);
    settings.connect_timeout = Duration::from_millis(100);
    let error = Session::open(fake.connector(), settings)
        .await
        .err()
        .expect("too slow");
    assert!(error.to_string().contains("connect_timeout"), "{error}");
}

#[tokio::test]
async fn a_connection_attempt_is_bounded() {
    let fake = Fake {
        connect_delay: Duration::from_millis(600),
        ..Fake::default()
    };
    let mut settings = settings(true, false);
    settings.connect_timeout = Duration::from_millis(100);
    let error = Session::open(fake.connector(), settings)
        .await
        .err()
        .expect("too slow");
    assert!(error.to_string().contains("db:1521/XE"), "{error}");
}

/// Both kinds of stop, for a request that waits for one whose caller left.
#[rstest]
#[case::ctrl_c(true)]
#[case::timeout(false)]
fn a_request_stopped_while_the_last_one_settles_never_runs(#[case] ctrl_c: bool) {
    let flag = Arc::new(AtomicBool::new(false));
    set_thread_interrupt_flag(Some(flag.clone()));
    runtime().block_on(async {
        let fake = Fake::default();
        let mut settings = settings(true, false);
        if !ctrl_c {
            settings.hardened_timeout = Some(Duration::from_millis(100));
        }
        let session = Session::open(fake.connector(), settings)
            .await
            .expect("session");
        let dropped = tokio::time::timeout(
            Duration::from_millis(40),
            session.run("select busy", NO_LIMITS),
        )
        .await;
        assert!(dropped.is_err());
        if ctrl_c {
            let trigger = flag.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(60));
                trigger.store(true, Ordering::Relaxed);
            });
        }
        let error = session
            .run("insert b", NO_LIMITS)
            .await
            .expect_err("stopped");
        let expected = if ctrl_c { "interrupted" } else { "timed out" };
        assert!(error.to_string().contains(expected), "{error}");
        flag.store(false, Ordering::Relaxed);
        // the first request is over by now
        tokio::time::sleep(Duration::from_millis(250)).await;
        session
            .run("insert c", NO_LIMITS)
            .await
            .expect("free again");
        assert!(!fake.log().contains(&"insert b".to_string()));
        assert_eq!(fake.connections(), 1);
    });
    set_thread_interrupt_flag(None);
}

#[test]
fn a_request_stopped_while_it_reconnects_never_runs() {
    runtime().block_on(async {
        let fake = Fake {
            connect_delay: Duration::from_millis(400),
            ..Fake::default()
        };
        let mut settings = settings(true, false);
        settings.hardened_timeout = Some(Duration::from_millis(100));
        let session = Session::open(fake.connector(), settings)
            .await
            .expect("session");
        session
            .run("select lost", NO_LIMITS)
            .await
            .expect_err("lost");
        fake.log();
        let error = session
            .run("insert b", NO_LIMITS)
            .await
            .expect_err("too slow");
        assert!(matches!(error, DatabaseError::Timeout(_)), "{error}");
        assert!(!fake.log().contains(&"insert b".to_string()));
    });
}

#[test]
fn a_timeout_stays_a_timeout_when_the_session_is_lost() {
    runtime().block_on(async {
        let fake = Fake::default();
        let mut settings = settings(true, false);
        settings.hardened_timeout = Some(Duration::from_millis(100));
        let session = Session::open(fake.connector(), settings)
            .await
            .expect("session");
        let error = session
            .run("select slow lost", NO_LIMITS)
            .await
            .expect_err("slow");
        assert!(matches!(error, DatabaseError::Timeout(_)), "{error}");
        assert!(error.to_string().contains("ORA-03113"), "{error}");
        assert!(error.to_string().contains("session was closed"), "{error}");
    });
}

/// Under the default autocommit too: what follows a lost transaction does not
/// run, and is committed, outside of it.
#[tokio::test]
async fn a_transaction_lost_in_front_of_the_user_stops_the_next_statement() {
    let fake = Fake::default();
    let session = fake.session(true, false).await;
    session
        .run("savepoint a", NO_LIMITS)
        .await
        .expect("savepoint");
    session.run("insert a", NO_LIMITS).await.expect("insert");
    session
        .run("select lost", NO_LIMITS)
        .await
        .expect_err("lost");
    fake.log();
    let error = session
        .run("insert b", NO_LIMITS)
        .await
        .expect_err("told first");
    assert!(error.to_string().contains("rolled back"), "{error}");
    assert!(fake.log().is_empty());
    session.run("insert b", NO_LIMITS).await.expect("then runs");
}

#[rstest]
#[case::interrupted("commit interrupted")]
#[case::lost("commit lost")]
#[tokio::test]
async fn a_commit_in_doubt_is_never_called_rolled_back(#[case] commit: &str) {
    let fake = Fake::default();
    let session = fake.session(false, false).await;
    session.run("insert a", NO_LIMITS).await.expect("insert");
    let error = session
        .run(commit, NO_LIMITS)
        .await
        .expect_err("no answer")
        .to_string();
    assert!(error.contains("not confirmed"), "{error}");
    assert!(!error.contains("rolled back"), "{error}");
    session
        .run("select 1", NO_LIMITS)
        .await
        .expect("told already");
}

/// The caller leaves while a commit is on its way: the next statement says so.
#[rstest]
#[case::autocommit_interrupted(true, &[], "insert a", Some(FailureKind::Interrupted), 100)]
#[case::own_commit_interrupted(false, &["insert a"], "commit slow", None, 0)]
#[case::never_answers(true, &[], "insert a", None, 900)]
#[tokio::test]
async fn a_dropped_commit_is_reported_as_unknown(
    #[case] autocommit: bool,
    #[case] before: &[&str],
    #[case] last: &str,
    #[case] commit_fails: Option<FailureKind>,
    #[case] delay: u64,
) {
    let fake = Fake {
        commit_fails,
        commit_delay: Duration::from_millis(delay),
        ..Fake::default()
    };
    let session = fake.session(autocommit, false).await;
    for sql in before {
        session.run(sql, NO_LIMITS).await.expect(sql);
    }
    let dropped =
        tokio::time::timeout(Duration::from_millis(40), session.run(last, NO_LIMITS)).await;
    assert!(dropped.is_err());
    fake.log();
    let error = session
        .run("select 1", NO_LIMITS)
        .await
        .expect_err("told first")
        .to_string();
    assert!(error.contains("not confirmed"), "{error}");
    assert!(!error.contains("rolled back"), "{error}");
    assert!(!fake.log().contains(&"select 1".to_string()));
    session.run("select 1", NO_LIMITS).await.expect("then runs");
}

/// A cancel that came too late: the user believes nothing happened.
#[rstest]
#[case::committed(true, "was committed")]
#[case::left_open(false, "open transaction")]
#[tokio::test]
async fn a_dropped_statement_that_ran_is_reported(
    #[case] autocommit: bool,
    #[case] expected: &str,
) {
    let fake = Fake {
        commit_delay: Duration::from_millis(100),
        ..Fake::default()
    };
    let session = fake.session(autocommit, false).await;
    let sql = if autocommit {
        "insert a"
    } else {
        "insert busy"
    };
    let dropped =
        tokio::time::timeout(Duration::from_millis(40), session.run(sql, NO_LIMITS)).await;
    assert!(dropped.is_err());
    let error = session
        .run("insert b", NO_LIMITS)
        .await
        .expect_err("told first");
    assert!(error.to_string().contains(expected), "{error}");
    session.run("insert b", NO_LIMITS).await.expect("then runs");
}

#[tokio::test]
async fn a_dropped_rollback_that_ran_needs_no_word() {
    let fake = Fake::default();
    let session = fake.session(false, false).await;
    session.run("insert a", NO_LIMITS).await.expect("insert");
    let dropped = tokio::time::timeout(
        Duration::from_millis(40),
        session.run("rollback to busy", NO_LIMITS),
    )
    .await;
    assert!(dropped.is_err());
    session.run("select 1", NO_LIMITS).await.expect("runs");
}

/// The answer arrived long before anyone asked for it.
#[tokio::test]
async fn a_late_reader_still_gets_the_answer() {
    let fake = Fake::default();
    let session = fake.session(true, false).await;
    let dropped = tokio::time::timeout(
        Duration::from_millis(40),
        session.run("select busy", NO_LIMITS),
    )
    .await;
    assert!(dropped.is_err());
    tokio::time::sleep(Duration::from_millis(600)).await;
    session.run("select 1", NO_LIMITS).await.expect("reused");
    assert_eq!(fake.connections(), 1);
}

#[tokio::test]
async fn an_attempt_given_up_after_the_login_is_not_left_waiting() {
    let fake = Fake {
        schema_hangs: true,
        ..Fake::default()
    };
    let mut settings = settings(true, false);
    settings.connect_timeout = Duration::from_millis(100);
    let error = Session::open(fake.connector(), settings)
        .await
        .err()
        .expect("too slow");
    assert!(error.to_string().contains("connect_timeout"), "{error}");
    let started = Instant::now();
    while !fake.log().contains(&"<close>".to_string()) {
        assert!(started.elapsed() < Duration::from_secs(5), "still waiting");
        std::thread::sleep(Duration::from_millis(10));
    }
}

// -------------------------------------------------------------------- client

async fn client(fake: &Fake, url: &str) -> OracleClient {
    let info = info(url);
    let target = Target::from_info(&info).expect("target");
    OracleClient::open(info, target, fake.connector())
        .await
        .expect("client")
}

#[tokio::test]
async fn one_statement_at_a_time_as_typed() {
    let fake = Fake::default();
    let client = client(&fake, URL).await;
    client
        .execute_query("select q'[a;b]' from dual;")
        .await
        .expect("one");
    assert_eq!(fake.log()[0], "select q'[a;b]' from dual");
    let error = client
        .execute_query("select 1 from dual; select 2 from dual")
        .await
        .expect_err("two");
    assert!(error.to_string().contains("one statement"), "{error}");
    assert!(fake.log().is_empty());
    let dml = client.execute_query("delete from t").await.expect("dml");
    assert_eq!(dml, [["Rows affected"], ["1"]]);
}

#[tokio::test]
async fn the_row_limit_reaches_the_fetch_and_only_one_statement_sees_it() {
    let fake = Fake::default();
    let client = client(&fake, &format!("{URL}?max_rows=50")).await;
    client.prepare_result(ResultRequest {
        rows: 10,
        machine: false,
        keep: Some(10),
        explicit: false,
    });
    let first = client.execute_query("select n").await.expect("first");
    assert_eq!(first[1], ["11"]);
    let next = client.execute_query("select n").await.expect("next");
    assert_eq!(next[1], ["50"]);
}

#[tokio::test]
async fn read_only_is_guarded_before_the_server() {
    let fake = Fake::default();
    let mut connection = info(URL);
    connection.options.insert(
        dbcrust_core::database::OPT_HARDEN_READ_ONLY.to_string(),
        "1".to_string(),
    );
    let target = Target::from_info(&connection).expect("target");
    let client = OracleClient::open(connection, target, fake.connector())
        .await
        .expect("client");
    fake.log();
    for write in [
        "delete from t",
        "select s.nextval from dual",
        "begin null; end;",
        "select * from t for update",
    ] {
        assert!(client.execute_query(write).await.is_err(), "{write}");
    }
    assert!(fake.log().is_empty());
    client
        .execute_query("select 1 from dual")
        .await
        .expect("read");
}

#[rstest]
// nothing said: the connection's ceiling
#[case(usize::MAX, false, None, 100, (100, true))]
#[case(usize::MAX, false, None, 0, (0, false))]
// the default limit never raises or removes the ceiling
#[case(100, false, Some(100), 5, (5, true))]
#[case(0, false, None, 100, (100, true))]
// `--max-rows` does both
#[case(0, true, None, 100, (0, false))]
#[case(1000, true, None, 100, (1001, true))]
#[case(10, true, Some(10), 100, (11, false))]
#[case(1000, true, Some(1000), 100, (1001, false))]
#[case(0, false, Some(5), 0, (6, false))]
fn row_limits(
    #[case] asked: usize,
    #[case] explicit: bool,
    #[case] keep: Option<usize>,
    #[case] max_rows: usize,
    #[case] expected: (usize, bool),
) {
    let limits = limits(
        ResultRequest {
            rows: asked,
            machine: false,
            keep,
            explicit,
        },
        max_rows,
    );
    assert_eq!((limits.rows, limits.report_cut), expected);
}

#[rstest]
#[case("exec dbms_stats.gather(1)", true)]
#[case("EXECUTE p", true)]
#[case("desc emp", true)]
#[case("show errors", true)]
#[case("set serveroutput on", true)]
#[case("execute immediate 'x'", false)]
#[case("set transaction read only", false)]
#[case("select 'exec' from dual", false)]
fn sqlplus_commands_get_a_hint(#[case] sql: &str, #[case] hinted: bool) {
    assert_eq!(sqlplus_hint(sql).is_some(), hinted, "{sql}");
}

#[rstest]
#[case("create procedure p as begin null; end;", Some((None, "P")))]
#[case("CREATE OR REPLACE PACKAGE BODY hr.pkg AS END;", Some((Some("HR"), "PKG")))]
#[case("create trigger \"MyTrg\" before insert on t begin null; end;", Some((None, "MyTrg")))]
#[case("create table t (a number)", None)]
#[case("begin null; end;", None)]
#[case("create procedure if not exists p is begin null; end;", Some((None, "P")))]
#[case("create package body if not exists hr.p as end;", Some((Some("HR"), "P")))]
fn created_units(#[case] sql: &str, #[case] expected: Option<(Option<&str>, &str)>) {
    let expected = expected.map(|(owner, name)| (owner.map(str::to_string), name.to_string()));
    assert_eq!(created_unit(sql), expected);
}

// ------------------------------------------------------------ values, names

#[tokio::test]
async fn constraints_are_read_by_owner_and_name() {
    let fake = Fake {
        catalog: true,
        ..Fake::default()
    };
    let client = client(&fake, URL).await;
    let provider = client.get_metadata_provider();
    let table = provider
        .get_table_details("ORDERS", Some("APP_A"))
        .await
        .expect("details");
    // the referenced key is looked up by its own owner and name
    assert_eq!(
        *fake.key_lookups.lock().expect("log"),
        [["SHARED", "PK_COUNTRIES"]]
    );
    assert_eq!(
        table.foreign_keys[0].definition,
        "FOREIGN KEY (COUNTRY_ID) REFERENCES SHARED.COUNTRIES(ID)"
    );
    // only the NOT NULL of one column is the column's business
    let checks: Vec<_> = table.check_constraints.iter().map(|c| &c.name).collect();
    assert_eq!(checks, ["SYS_C02"]);
    assert_eq!(
        provider
            .get_functions(Some("MySchema"))
            .await
            .expect("functions"),
        ["DO_IT"]
    );
}

/// A LOB that fails with invalid data, `every` time or when a whole chunk is
/// asked for.
struct BadText {
    every: bool,
    reads: usize,
    left: usize,
}

impl std::io::Read for BadText {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.reads += 1;
        if self.every || (buf.len().is_multiple_of(1024 * 48) && self.left > 0) {
            return Err(std::io::Error::from(std::io::ErrorKind::InvalidData));
        }
        let read = self.left.min(3);
        buf[..read].fill(b'a');
        self.left -= read;
        Ok(read)
    }
}

#[test]
fn a_lob_chunk_is_retried_once() {
    // a surrogate pair cut in two: one unit less, and it reads
    let mut split = BadText {
        every: false,
        reads: 0,
        left: 3,
    };
    assert_eq!(value::read_text(&mut split, 100).expect("read"), b"aaa");
    // text that is not text is not asked for thousands of times
    let mut broken = BadText {
        every: true,
        reads: 0,
        left: 3,
    };
    assert!(value::read_text(&mut broken, 100).is_err());
    assert_eq!(broken.reads, 2);
}

#[test]
fn value_text() {
    use oracledb::{OracleIntervalYM, OracleTimestamp};
    let date = OracleTimestamp::new_date(2026, 3, 7).expect("date");
    assert_eq!(value::timestamp(&date, 0), "2026-03-07 00:00:00");
    let stamp = OracleTimestamp::new_timestamp(2026, 12, 27, 13, 5, 9, 1_200_000).expect("ts");
    assert_eq!(value::timestamp(&stamp, 6), "2026-12-27 13:05:09.001200");
    assert_eq!(value::timestamp(&stamp, 0), "2026-12-27 13:05:09");
    let months = OracleIntervalYM::new(-1, -6);
    assert_eq!(
        value::interval_ym(months.years(), months.months()),
        "-01-06"
    );
    assert_eq!(value::interval_ym(0, 3), "+00-03");
    assert_eq!(value::hex(&[0, 0xab, 0xff]), "00ABFF");
    assert_eq!(value::float(f64::NAN, "NaN".into()), "NaN");
    assert_eq!(value::float(-f64::INFINITY, "-inf".into()), "-Infinity");
    assert_eq!(value::float(1.5, "1.5".into()), "1.5");
}

#[test]
fn json_keys_are_sorted_and_strings_escaped() {
    use oracledb::JsonValue;
    let value = JsonValue::JsonObject(
        [
            ("b".to_string(), JsonValue::Null),
            (
                "a".to_string(),
                JsonValue::JsonArray(vec![
                    JsonValue::Boolean(true),
                    JsonValue::String("x\"\n".to_string()),
                ]),
            ),
        ]
        .into_iter()
        .collect(),
    );
    let mut text = String::new();
    value::json(&value, &mut text);
    assert_eq!(text, r#"{"a":[true,"x\"\n"],"b":null}"#);
}

#[rstest]
#[case(("NUMBER", "22", "", "", "0", ""), "NUMBER")]
#[case(("NUMBER", "22", "", "0", "0", ""), "NUMBER(*,0)")]
#[case(("NUMBER", "22", "10", "0", "0", ""), "NUMBER(10)")]
#[case(("NUMBER", "22", "10", "2", "0", ""), "NUMBER(10,2)")]
#[case(("VARCHAR2", "40", "", "", "10", "C"), "VARCHAR2(10 CHAR)")]
#[case(("VARCHAR2", "40", "", "", "40", "B"), "VARCHAR2(40)")]
#[case(("NVARCHAR2", "80", "", "", "40", "C"), "NVARCHAR2(40)")]
#[case(("TIMESTAMP(6)", "11", "", "6", "0", ""), "TIMESTAMP(6)")]
fn column_types(#[case] parts: (&str, &str, &str, &str, &str, &str), #[case] expected: &str) {
    let (data_type, length, precision, scale, chars, used) = parts;
    assert_eq!(
        column_type(data_type, length, precision, scale, chars, used),
        expected
    );
}

#[test]
fn listed_names_say_the_schema_only_when_it_is_not_the_current_one() {
    assert_eq!(listed_name("SCOTT", "EMP", "SCOTT"), "EMP");
    assert_eq!(listed_name("HR", "EMP", "SCOTT"), "HR.EMP");
    assert_eq!(listed_name("SCOTT", "a.b", "SCOTT"), "\"a.b\"");
    assert_eq!(listed_name("SCOTT", "MyTab", "SCOTT"), "\"MyTab\"");
    assert_eq!(listed_name("Hr", "EMP", "SCOTT"), "\"Hr\".EMP");
}

// ---------------------------------------------------------------------- live

/// `ORACLE_URL=oracle://user:password@localhost:1521/FREEPDB1`
async fn live() -> Option<OracleClient> {
    live_with(&[]).await
}

/// [`live`] with connection options added.
async fn live_with(options: &[(&str, &str)]) -> Option<OracleClient> {
    let url = std::env::var("ORACLE_URL").ok()?;
    let mut info = info(&url);
    for (key, value) in options {
        info.options.insert(key.to_string(), value.to_string());
    }
    Some(
        OracleClient::new(info)
            .await
            .expect("connect to ORACLE_URL"),
    )
}

/// A name no other run and no existing object has: the live tests only ever
/// drop what they created.
fn unique(kind: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    format!(
        "DBC_{kind}_{}_{}",
        std::process::id(),
        nanos % 1_000_000_000
    )
}

async fn rows(client: &OracleClient, sql: &str) -> Vec<Vec<String>> {
    client
        .execute_query(sql)
        .await
        .unwrap_or_else(|error| panic!("{sql}: {error}"))
}

#[tokio::test]
async fn live_values() {
    let Some(client) = live().await else {
        return;
    };
    let got = rows(
        &client,
        "select 0.1 as a, 12345678901234567890123456789012345678 as b, \
                date '2026-12-27' as c, timestamp '2026-12-27 13:05:09.5' as d, \
                hextoraw('00ff') as e, to_clob('héllo') as f, \
                numtodsinterval(90, 'minute') as g, cast(null as varchar2(5)) as h, \
                cast(1.5 as binary_double) as i from dual",
    )
    .await;
    assert_eq!(got[0], ["A", "B", "C", "D", "E", "F", "G", "H", "I"]);
    assert_eq!(
        got[1],
        [
            "0.1",
            "12345678901234567890123456789012345678",
            "2026-12-27 00:00:00",
            "2026-12-27 13:05:09.500000000",
            "00FF",
            "héllo",
            "+00 01:30:00.000000000",
            "NULL",
            "1.5"
        ]
    );
}

#[tokio::test]
async fn live_objects_and_catalog() {
    let Some(client) = live().await else {
        return;
    };
    let (parent_name, child_name) = (unique("P"), unique("C"));
    let (check_name, procedure) = (unique("CK"), unique("PR"));
    rows(
        &client,
        &format!(
            "create table {parent_name} \
             (id number(10) primary key, name varchar2(40 char) not null)"
        ),
    )
    .await;
    rows(
        &client,
        &format!(
            "create table {child_name} (id number(10), \
             parent number(10) references {parent_name}, \
             constraint {check_name} check (id > 0))"
        ),
    )
    .await;
    rows(
        &client,
        &format!("insert into {parent_name} values (1, 'one')"),
    )
    .await;
    let provider = client.get_metadata_provider();
    let tables = provider.get_tables(None).await.expect("tables");
    assert!(tables.contains(&parent_name), "{tables:?}");
    let parent = provider
        .get_table_details(&parent_name, None)
        .await
        .expect("details");
    assert_eq!(parent.columns[0].data_type, "NUMBER(10)");
    assert!(parent.indexes.iter().any(|index| index.is_primary));
    assert_eq!(parent.referenced_by.len(), 1);
    let child = provider
        .get_table_details(&child_name, None)
        .await
        .expect("details");
    assert_eq!(child.foreign_keys.len(), 1);
    assert_eq!(child.check_constraints.len(), 1);

    let errors = rows(
        &client,
        &format!("create procedure {procedure} as begin nope; end;"),
    )
    .await;
    assert_eq!(errors[0][0], "Created with errors");
    rows(&client, &format!("drop procedure {procedure}")).await;
    rows(&client, &format!("drop table {child_name} purge")).await;
    rows(&client, &format!("drop table {parent_name} purge")).await;
}

#[tokio::test]
async fn live_interrupt_keeps_the_session() {
    let Some(client) = live_with(&[("dbcrust_harden_timeout_secs", "2")]).await else {
        return;
    };
    let sid = "select sys_context('userenv', 'sid') as sid from dual";
    let before = rows(&client, sid).await;
    const SLOW: &str = "select count(*) from all_objects a, all_objects b, all_objects c";
    // the driver's own timeout
    let error = client.execute_query(SLOW).await.expect_err("too slow");
    assert!(matches!(error, DatabaseError::Timeout(_)), "{error}");
    assert_eq!(rows(&client, sid).await, before);
    // and a caller that gives up
    assert!(
        tokio::time::timeout(Duration::from_secs(1), client.execute_query(SLOW))
            .await
            .is_err()
    );
    assert_eq!(rows(&client, sid).await, before);
}

#[tokio::test]
async fn live_read_only() {
    let Some(writer) = live().await else {
        return;
    };
    let Some(reader) = live_with(&[("dbcrust_harden_read_only", "1")]).await else {
        return;
    };
    let table = unique("RO");
    rows(&writer, &format!("create table {table} (id number)")).await;
    for write in [
        format!("insert into {table} values (1)"),
        format!("begin insert into {table} values (1); commit; end;"),
        format!("select 1 from dual -- a\r/*\n; insert into {table} values (1) -- */"),
    ] {
        assert!(reader.execute_query(&write).await.is_err(), "{write}");
    }
    let count = format!("select count(*) as n from {table}");
    assert_eq!(read_only_rows(&reader, &count).await[1], ["0"]);
    rows(&writer, &format!("drop table {table} purge")).await;
}

/// A read-only transaction refuses a table created a moment ago with
/// ORA-01466 until the server's SCN-to-time map moves past its creation: retry
/// for a few seconds, as a user would.
async fn read_only_rows(client: &OracleClient, sql: &str) -> Vec<Vec<String>> {
    for _ in 0..20 {
        match client.execute_query(sql).await {
            Ok(rows) => return rows,
            Err(error) if error.to_string().contains("ORA-01466") => {
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
            Err(error) => panic!("{sql}: {error}"),
        }
    }
    panic!("{sql}: still ORA-01466 after 10 s")
}

/// The two layers behind the guard, each on its own: the guard is not asked.
#[tokio::test]
async fn live_the_server_refuses_what_gets_past_the_guard() {
    let Some(writer) = live().await else {
        return;
    };
    let table = unique("SV");
    rows(&writer, &format!("create table {table} (id number)")).await;
    let insert = format!("insert into {table} values (1)");
    let url = std::env::var("ORACLE_URL").expect("set for a live test");
    let mut connection = info(&url);
    let target = Target::from_info(&connection).expect("target");

    let mut plain = thin::connect(&target).expect("connect");
    // the statement is a good one on an ordinary session
    plain.backend.execute(&insert).expect("insert");
    plain.backend.rollback().expect("rollback");
    // the transaction DBCrust puts around each statement
    let failure = Transactions::new(true, true, Arc::default())
        .run(
            &mut *plain.backend,
            &insert,
            NO_LIMITS,
            &AtomicBool::new(false),
        )
        .expect_err("a write in a read-only transaction");
    assert!(failure.message.contains("ORA-01456"), "{failure:?}");
    plain.backend.close();

    // the session setting, which 23ai and later have
    let major = plain.server_version.split('.').next();
    if major.and_then(|n| n.parse::<u32>().ok()) >= Some(23) {
        connection.options.insert(
            dbcrust_core::database::OPT_HARDEN_READ_ONLY.to_string(),
            "1".to_string(),
        );
        let target = Target::from_info(&connection).expect("target");
        let mut hardened = thin::connect(&target).expect("connect");
        hardened
            .backend
            .execute(&insert)
            .expect_err("a write on a read-only session");
        hardened.backend.close();
    }

    let count = format!("select count(*) as n from {table}");
    assert_eq!(rows(&writer, &count).await[1], ["0"]);
    rows(&writer, &format!("drop table {table} purge")).await;
}

#[tokio::test]
async fn live_a_failed_ddl_keeps_the_open_transaction() {
    let Some(client) = live().await else {
        return;
    };
    let table = unique("TX");
    rows(&client, &format!("create table {table} (id number)")).await;
    rows(&client, "savepoint before_insert").await;
    rows(&client, &format!("insert into {table} values (1)")).await;
    assert!(client.execute_query("create table (").await.is_err());
    // the row is still there to roll back
    let count = format!("select count(*) as n from {table}");
    assert_eq!(rows(&client, &count).await[1], ["1"]);
    rows(&client, "rollback").await;
    assert_eq!(rows(&client, &count).await[1], ["0"]);
    rows(&client, &format!("drop table {table} purge")).await;
}

#[tokio::test]
async fn live_cut_rows_and_long_values() {
    let Some(client) = live_with(&[("max_rows", "5")]).await else {
        return;
    };
    let got = rows(
        &client,
        "select level as n from dual connect by level <= 20",
    )
    .await;
    assert_eq!(got.len(), 6, "{got:?}");

    // a LOB longer than a screen keeps, made of two-byte characters, from a
    // function declared in the query
    let got = rows(
        &client,
        "with function long_text return clob is c clob; begin \
         for i in 1..10 loop c := c || rpad('é', 16000, 'é'); end loop; return c; end; \
         select long_text() as c from dual",
    )
    .await;
    assert!(got[1][0].contains("truncated"), "{}", got[1][0].len());
    assert!(got[1][0].starts_with("éé"));

    // several rows sharing one temporary LOB
    let got = rows(
        &client,
        "select (select to_clob('x') from dual) as c from dual connect by level <= 5",
    )
    .await;
    assert_eq!(got[1..], vec![vec!["x".to_string()]; 5]);
}

#[tokio::test]
async fn live_null_values_without_a_text_form() {
    let Some(client) = live().await else {
        return;
    };
    let table = unique("NL");
    rows(&client, &format!("create table {table} (b bfile)")).await;
    rows(&client, &format!("insert into {table} values (null)")).await;
    let got = rows(&client, &format!("select b from {table}")).await;
    assert_eq!(got[1], ["NULL"]);
    let got = rows(
        &client,
        "select cast(null as sys.odcivarchar2list) as o from dual",
    )
    .await;
    assert_eq!(got[1], ["NULL"]);
    rows(&client, &format!("drop table {table} purge")).await;
}
