//! The session against a live server (`MYSQL_URL`, one-test-at-a-time:
//! `--test-threads=1`, they share the process-wide query timeout) and against
//! a fake one (no server needed).
//!
//! The scenarios are the ways a held connection can be lost: a statement run
//! after the loss must never autocommit what was typed inside a transaction.

use super::*;
use dbcrust_core::database::{DatabaseClient, DatabaseError};
use sqlx::{ConnectOptions, Executor};
use std::time::{Duration, Instant};

/// The live tests share one server, a handful of table names and the
/// process-wide query timeout some of them set: they take turns, so a
/// parallel `cargo test` is as reliable as `--test-threads=1`.
static LIVE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn live_url() -> Option<String> {
    std::env::var("MYSQL_URL")
        .ok()
        .filter(|url| !url.is_empty())
}

async fn client_for(url: &str) -> MySqlClient {
    let info = ConnectionInfo::parse_url(url).expect("the URL parses");
    MySqlClient::new(info).await.expect("the server connects")
}

async fn live(options: &str) -> Option<MySqlClient> {
    let url = live_url()?;
    let url = if options.is_empty() {
        url
    } else {
        format!("{}/?{options}", url.trim_end_matches('/'))
    };
    Some(client_for(&url).await)
}

/// A second session, the way "another user" kills a connection.
async fn side() -> sqlx::mysql::MySqlConnection {
    use std::str::FromStr;
    let url = live_url().expect("MYSQL_URL");
    sqlx::mysql::MySqlConnectOptions::from_str(&url)
        .unwrap()
        .connect()
        .await
        .expect("the side session connects")
}

async fn scalar(client: &MySqlClient, sql: &str) -> String {
    client
        .execute_query(sql)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"))[1][0]
        .clone()
}

/// The server's id of the client's connection.
async fn connection_id(client: &MySqlClient) -> u64 {
    scalar(client, "SELECT CONNECTION_ID()")
        .await
        .parse()
        .unwrap()
}

/// Kill the client's connection from another session and give the server a
/// moment to close it.
async fn kill_connection(client: &MySqlClient) {
    let id = connection_id(client).await;
    side()
        .await
        .execute(sqlx::AssertSqlSafe(format!("KILL {id}")))
        .await
        .expect("KILL");
    tokio::time::sleep(Duration::from_millis(300)).await;
}

async fn fresh_table(client: &MySqlClient, name: &str) {
    client
        .execute_query(&format!("DROP TABLE IF EXISTS {name}"))
        .await
        .unwrap();
    client
        .execute_query(&format!(
            "CREATE TABLE {name} (id INT PRIMARY KEY, x INT) ENGINE=InnoDB"
        ))
        .await
        .unwrap();
}

async fn ids(client: &MySqlClient, table: &str) -> String {
    let rows = client
        .execute_query(&format!("SELECT id FROM {table} ORDER BY id"))
        .await
        .unwrap();
    rows.iter()
        .skip(1)
        .map(|row| row[0].clone())
        .collect::<Vec<_>>()
        .join(",")
}

fn is_lost_transaction(error: &DatabaseError) -> bool {
    error.to_string().contains("statement was not run")
}

/// Item 1a: `BEGIN`, the server drops the connection, `DELETE`: the DELETE is
/// refused (it would have run in autocommit and been committed), and the
/// statement after that runs normally.
#[tokio::test]
async fn live_a_delete_after_a_lost_begin_is_refused_not_autocommitted() {
    let _live = LIVE.lock().await;
    let Some(client) = live("").await else {
        eprintln!("skipping: MYSQL_URL is not set");
        return;
    };
    fresh_table(&client, "v1b_s_a").await;
    client
        .execute_query("INSERT INTO v1b_s_a VALUES (1, 0), (2, 0), (3, 0)")
        .await
        .unwrap();
    client.execute_query("BEGIN").await.unwrap();
    kill_connection(&client).await;

    let error = client
        .execute_query("DELETE FROM v1b_s_a")
        .await
        .expect_err("the DELETE must not run");
    assert!(is_lost_transaction(&error), "{error}");
    assert_eq!(ids(&client, "v1b_s_a").await, "1,2,3", "nothing deleted");
    // the next statement runs normally, on the new connection
    client
        .execute_query("DELETE FROM v1b_s_a WHERE id = 3")
        .await
        .unwrap();
    assert_eq!(ids(&client, "v1b_s_a").await, "1,2");
    client.execute_query("DROP TABLE v1b_s_a").await.unwrap();
}

/// The "connection killed at step X" matrix: at no step is a write committed
/// outside the transaction it was typed in, and `COMMIT` on a lost connection
/// is an error, never a success.
#[tokio::test]
async fn live_a_connection_killed_at_every_step_never_commits_a_stray_write() {
    let _live = LIVE.lock().await;
    let Some(client) = live("").await else {
        eprintln!("skipping: MYSQL_URL is not set");
        return;
    };
    fresh_table(&client, "v1b_s_m").await;

    // before BEGIN: nothing was open, the whole transaction runs on the new connection
    kill_connection(&client).await;
    client.execute_query("BEGIN").await.unwrap();
    client
        .execute_query("INSERT INTO v1b_s_m VALUES (1, 0)")
        .await
        .unwrap();
    client.execute_query("COMMIT").await.unwrap();
    assert_eq!(ids(&client, "v1b_s_m").await, "1");

    // after BEGIN: the write is refused
    client.execute_query("BEGIN").await.unwrap();
    kill_connection(&client).await;
    let error = client
        .execute_query("INSERT INTO v1b_s_m VALUES (2, 0)")
        .await
        .expect_err("after BEGIN");
    assert!(is_lost_transaction(&error), "{error}");
    assert_eq!(ids(&client, "v1b_s_m").await, "1");

    // after a write: the next write is refused and the first one is gone
    client.execute_query("BEGIN").await.unwrap();
    client
        .execute_query("INSERT INTO v1b_s_m VALUES (3, 0)")
        .await
        .unwrap();
    kill_connection(&client).await;
    let error = client
        .execute_query("INSERT INTO v1b_s_m VALUES (4, 0)")
        .await
        .expect_err("after a write");
    assert!(is_lost_transaction(&error), "{error}");
    assert_eq!(
        ids(&client, "v1b_s_m").await,
        "1",
        "3 was rolled back with the connection"
    );

    // before COMMIT: an error, not a success, and nothing committed
    client.execute_query("BEGIN").await.unwrap();
    client
        .execute_query("INSERT INTO v1b_s_m VALUES (5, 0)")
        .await
        .unwrap();
    kill_connection(&client).await;
    let error = client
        .execute_query("COMMIT")
        .await
        .expect_err("COMMIT on a lost connection must fail");
    assert!(is_lost_transaction(&error), "{error}");
    assert_eq!(ids(&client, "v1b_s_m").await, "1");

    // before ROLLBACK: an error too (it says the transaction is gone); nothing committed
    client.execute_query("BEGIN").await.unwrap();
    client
        .execute_query("INSERT INTO v1b_s_m VALUES (6, 0)")
        .await
        .unwrap();
    kill_connection(&client).await;
    let error = client
        .execute_query("ROLLBACK")
        .await
        .expect_err("ROLLBACK on a lost connection says so");
    assert!(is_lost_transaction(&error), "{error}");
    assert_eq!(ids(&client, "v1b_s_m").await, "1");

    // during a statement: the statement fails, the transaction is lost, the next
    // statement is refused, then everything runs again
    client.execute_query("BEGIN").await.unwrap();
    client
        .execute_query("INSERT INTO v1b_s_m VALUES (7, 0)")
        .await
        .unwrap();
    let id = connection_id(&client).await;
    let killer = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(700)).await;
        side()
            .await
            .execute(sqlx::AssertSqlSafe(format!("KILL {id}")))
            .await
            .expect("KILL");
    });
    let started = Instant::now();
    let during = client
        .execute_query("UPDATE v1b_s_m SET x = SLEEP(20) WHERE id = 1")
        .await;
    killer.await.unwrap();
    assert!(
        during.is_err(),
        "the statement was killed with its connection"
    );
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "{:?}",
        started.elapsed()
    );
    let error = client
        .execute_query("INSERT INTO v1b_s_m VALUES (8, 0)")
        .await
        .expect_err("after a statement killed with its connection");
    assert!(is_lost_transaction(&error), "{error}");
    assert_eq!(ids(&client, "v1b_s_m").await, "1");
    // and a transaction can be started again
    client.execute_query("BEGIN").await.unwrap();
    client
        .execute_query("INSERT INTO v1b_s_m VALUES (9, 0)")
        .await
        .unwrap();
    client.execute_query("COMMIT").await.unwrap();
    assert_eq!(ids(&client, "v1b_s_m").await, "1,9");
    client.execute_query("DROP TABLE v1b_s_m").await.unwrap();
}

/// Item 1b: a statement killed because of the time limit leaves a session
/// that answers at once, with TLS and without, for a `SELECT` (the server's
/// own limit) and an `UPDATE … SLEEP` (the client's kill), also inside a
/// transaction.
#[tokio::test]
async fn live_a_killed_statement_leaves_a_working_session_with_and_without_tls() {
    let _live = LIVE.lock().await;
    let Some(_) = live_url() else {
        eprintln!("skipping: MYSQL_URL is not set");
        return;
    };
    for options in ["ssl-mode=disabled", "ssl-mode=required", ""] {
        let Some(client) = live(options).await else {
            return;
        };
        let cipher = client
            .execute_query("SHOW SESSION STATUS LIKE 'Ssl_cipher'")
            .await
            .unwrap()[1][1]
            .clone();
        match options {
            "ssl-mode=disabled" => assert!(cipher.is_empty(), "plain: {cipher}"),
            "ssl-mode=required" => assert!(!cipher.is_empty(), "TLS expected"),
            _ => {}
        }
        fresh_table(&client, "v1b_s_k").await;
        client
            .execute_query("INSERT INTO v1b_s_k VALUES (1, 0)")
            .await
            .unwrap();
        client.execute_query("BEGIN").await.unwrap();
        client
            .execute_query("INSERT INTO v1b_s_k VALUES (2, 0)")
            .await
            .unwrap();

        dbcrust_core::database::set_query_timeout_seconds(1);
        // a real SELECT the server cannot finish in a second
        let started = Instant::now();
        let heavy = client
            .execute_query(
                "SELECT count(*) FROM information_schema.columns a, \
                 information_schema.columns b, information_schema.columns c",
            )
            .await;
        let select_took = started.elapsed();
        // an UPDATE: no server limit covers it, the client asks for the kill
        let started = Instant::now();
        let update = client
            .execute_query("UPDATE v1b_s_k SET x = SLEEP(20) WHERE id = 1")
            .await;
        let update_took = started.elapsed();
        dbcrust_core::database::set_query_timeout_seconds(30);

        assert!(
            matches!(heavy, Err(DatabaseError::Timeout(_))),
            "[{options}] {heavy:?}"
        );
        assert!(
            select_took < Duration::from_secs(8),
            "[{options}] {select_took:?}"
        );
        assert!(
            matches!(update, Err(DatabaseError::Timeout(_))),
            "[{options}] {update:?}"
        );
        assert!(
            update_took < Duration::from_secs(8),
            "[{options}] {update_took:?}"
        );

        // the session carries on, quickly, and the transaction is still open
        let started = Instant::now();
        assert_eq!(scalar(&client, "SELECT count(*) FROM v1b_s_k").await, "2");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "[{options}] the next statement waited {:?}",
            started.elapsed()
        );
        client.execute_query("ROLLBACK").await.unwrap();
        assert_eq!(scalar(&client, "SELECT count(*) FROM v1b_s_k").await, "1");
        client.execute_query("DROP TABLE v1b_s_k").await.unwrap();
    }
}

/// Item 1e: a statement cancelled from outside (the future dropped) is killed
/// on the server before the next one may start, and `close` waits for the kill.
#[tokio::test]
async fn live_a_dropped_statement_is_killed_before_the_next_one_and_close_waits() {
    let _live = LIVE.lock().await;
    let Some(mut client) = live("").await else {
        eprintln!("skipping: MYSQL_URL is not set");
        return;
    };
    let database = scalar(&client, "SELECT DATABASE()").await;
    fresh_table(&client, "v1b_s_d").await;
    client
        .execute_query("INSERT INTO v1b_s_d VALUES (1, 0)")
        .await
        .unwrap();
    let started = Instant::now();
    let cancelled = tokio::time::timeout(
        Duration::from_millis(500),
        client.execute_query("UPDATE v1b_s_d SET x = SLEEP(30) WHERE id = 1 /* v1b_dropped */"),
    )
    .await;
    assert!(cancelled.is_err(), "the statement was still running");
    // the row lock of the dying statement is gone before this one runs
    client
        .execute_query("UPDATE v1b_s_d SET x = 5 WHERE id = 1")
        .await
        .unwrap();
    assert_eq!(
        scalar(&client, "SELECT x FROM v1b_s_d WHERE id = 1").await,
        "5"
    );
    assert!(
        started.elapsed() < Duration::from_secs(12),
        "{:?}",
        started.elapsed()
    );

    // a one-shot run ends with the kill sent: close() waits for it
    let cancelled = tokio::time::timeout(
        Duration::from_millis(500),
        client.execute_query("UPDATE v1b_s_d SET x = SLEEP(30) WHERE id = 1 /* v1b_dropped */"),
    )
    .await;
    assert!(cancelled.is_err());
    client.close().await.unwrap();
    let mut other = side().await;
    let leftover: Vec<(String,)> = sqlx::query_as(
        "SELECT info FROM information_schema.processlist WHERE info LIKE '%v1b_dropped%' \
         AND info NOT LIKE '%processlist%'",
    )
    .fetch_all(&mut other)
    .await
    .unwrap();
    assert!(
        leftover.is_empty(),
        "still running after close: {leftover:?}"
    );
    let mut cleanup = side().await;
    cleanup
        .execute(sqlx::AssertSqlSafe(format!(
            "DROP TABLE `{database}`.v1b_s_d"
        )))
        .await
        .unwrap();
}

/// Something else may find the connection gone first (completion asking for
/// table names, `\c`, `\conninfo`): it replaces the connection, and the
/// statement typed inside the lost transaction is still refused.
#[tokio::test]
async fn live_metadata_or_a_database_switch_does_not_swallow_the_lost_transaction() {
    let _live = LIVE.lock().await;
    let Some(mut client) = live("").await else {
        eprintln!("skipping: MYSQL_URL is not set");
        return;
    };
    fresh_table(&client, "v1b_s_n").await;
    let original = scalar(&client, "SELECT DATABASE()").await;
    for how in ["metadata", "switch", "is_connected"] {
        client.execute_query("BEGIN").await.unwrap();
        client
            .execute_query("INSERT INTO v1b_s_n VALUES (1, 0)")
            .await
            .unwrap();
        kill_connection(&client).await;
        match how {
            "metadata" => {
                client
                    .get_metadata_provider()
                    .get_tables(None)
                    .await
                    .unwrap();
            }
            "switch" => client.connect_to_database(&original).await.unwrap(),
            _ => assert!(client.is_connected().await),
        }
        let error = client
            .execute_query("INSERT INTO v1b_s_n VALUES (2, 0)")
            .await
            .expect_err("the INSERT must not run");
        assert!(is_lost_transaction(&error), "[{how}] {error}");
        assert_eq!(
            ids(&client, "v1b_s_n").await,
            "",
            "[{how}] nothing committed"
        );
    }
    client.execute_query("DROP TABLE v1b_s_n").await.unwrap();
}

/// Ctrl-C (the interrupt flag) stops the running statement on the server and
/// leaves the session, and the transaction it holds, usable.
#[tokio::test]
async fn live_ctrl_c_cancels_the_statement_and_keeps_the_transaction() {
    let _live = LIVE.lock().await;
    let Some(client) = live("").await else {
        eprintln!("skipping: MYSQL_URL is not set");
        return;
    };
    fresh_table(&client, "v1b_s_i").await;
    client
        .execute_query("INSERT INTO v1b_s_i VALUES (1, 0)")
        .await
        .unwrap();
    client.execute_query("BEGIN").await.unwrap();
    client
        .execute_query("INSERT INTO v1b_s_i VALUES (2, 0)")
        .await
        .unwrap();

    // this thread's flag, so no other test is cancelled with it
    let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    dbcrust_core::database::set_thread_interrupt_flag(Some(flag.clone()));
    let started = Instant::now();
    let (outcome, ()) = tokio::join!(
        client.execute_query("UPDATE v1b_s_i SET x = SLEEP(20) WHERE id = 1"),
        async {
            tokio::time::sleep(Duration::from_millis(600)).await;
            flag.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    );
    flag.store(false, std::sync::atomic::Ordering::Relaxed);
    dbcrust_core::database::set_thread_interrupt_flag(None);

    let error = outcome.expect_err("cancelled");
    assert!(error.to_string().contains("cancelled"), "{error}");
    assert!(
        started.elapsed() < Duration::from_secs(8),
        "{:?}",
        started.elapsed()
    );
    // the transaction is still open on the same connection
    assert_eq!(scalar(&client, "SELECT count(*) FROM v1b_s_i").await, "2");
    client.execute_query("ROLLBACK").await.unwrap();
    assert_eq!(scalar(&client, "SELECT count(*) FROM v1b_s_i").await, "1");
    client.execute_query("DROP TABLE v1b_s_i").await.unwrap();
}

/// Item 1d: a typed `USE db` is remembered and applied again after a
/// reconnect; when it cannot be applied the statement is not run.
#[tokio::test]
async fn live_a_typed_use_survives_a_reconnect() {
    let _live = LIVE.lock().await;
    let Some(client) = live("").await else {
        eprintln!("skipping: MYSQL_URL is not set");
        return;
    };
    for sql in [
        "DROP DATABASE IF EXISTS v1b_s_db2",
        "CREATE DATABASE v1b_s_db2",
        "DROP TABLE IF EXISTS v1b_s_u",
        "CREATE TABLE v1b_s_u (id INT)",
        "CREATE TABLE v1b_s_db2.v1b_s_u (id INT)",
    ] {
        client.execute_query(sql).await.unwrap();
    }
    client.execute_query("USE v1b_s_db2").await.unwrap();
    assert_eq!(scalar(&client, "SELECT DATABASE()").await, "v1b_s_db2");

    kill_connection(&client).await;
    client
        .execute_query("INSERT INTO v1b_s_u VALUES (1)")
        .await
        .unwrap();
    assert_eq!(scalar(&client, "SELECT DATABASE()").await, "v1b_s_db2");
    assert_eq!(
        scalar(&client, "SELECT count(*) FROM v1b_s_db2.v1b_s_u").await,
        "1",
        "the row landed in the selected database"
    );

    // the database is dropped under the session, then the connection dies:
    // the statement is not run (it would land in no database / the old one),
    // the error is the server's and comes at once
    client
        .execute_query("DROP DATABASE v1b_s_db2")
        .await
        .unwrap();
    kill_connection(&client).await;
    let started = Instant::now();
    let error = client
        .execute_query("INSERT INTO v1b_s_u VALUES (2)")
        .await
        .expect_err("the selected database is gone");
    assert!(
        error
            .to_string()
            .to_lowercase()
            .contains("no database selected"),
        "{error}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "{:?}",
        started.elapsed()
    );

    // `\c other` still works
    let mut client = client;
    let original = std::env::var("MYSQL_URL")
        .ok()
        .and_then(|url| ConnectionInfo::parse_url(&url).ok())
        .and_then(|info| info.database)
        .unwrap_or_else(|| "mysql".to_string());
    client.connect_to_database(&original).await.unwrap();
    assert_eq!(scalar(&client, "SELECT DATABASE()").await, original);
    // the old database's table of the same name is untouched by the refused INSERT
    assert_eq!(scalar(&client, "SELECT count(*) FROM v1b_s_u").await, "0");
    client.execute_query("DROP TABLE v1b_s_u").await.unwrap();
}

/// Item 1f: the server-side time limit is set again after a reconnect.
#[tokio::test]
async fn live_the_server_time_limit_is_armed_again_after_a_reconnect() {
    let _live = LIVE.lock().await;
    let Some(client) = live("").await else {
        eprintln!("skipping: MYSQL_URL is not set");
        return;
    };
    let heavy = "SELECT count(*) FROM information_schema.columns a, \
                 information_schema.columns b, information_schema.columns c";
    dbcrust_core::database::set_query_timeout_seconds(1);
    let first = client.execute_query(heavy).await;
    kill_connection(&client).await;
    let second = client.execute_query(heavy).await;
    dbcrust_core::database::set_query_timeout_seconds(30);
    for outcome in [first, second] {
        let error = outcome.expect_err("the limit stops it");
        assert!(
            matches!(&error, DatabaseError::Timeout(text) if text.contains("by the server")),
            "stopped by the server's own limit, not the client's: {error:?}"
        );
    }
}

/// Item 1g: `SET autocommit=0` is an open transaction; DDL's implicit commit
/// ends it; a temporary table does not.
#[tokio::test]
async fn live_autocommit_off_counts_as_a_transaction() {
    let _live = LIVE.lock().await;
    let Some(client) = live("").await else {
        eprintln!("skipping: MYSQL_URL is not set");
        return;
    };
    fresh_table(&client, "v1b_s_c").await;
    client.execute_query("SET autocommit=0").await.unwrap();
    client
        .execute_query("INSERT INTO v1b_s_c VALUES (1, 0)")
        .await
        .unwrap();
    kill_connection(&client).await;
    let error = client
        .execute_query("INSERT INTO v1b_s_c VALUES (2, 0)")
        .await
        .expect_err("autocommit was off: the write would have been committed");
    assert!(is_lost_transaction(&error), "{error}");
    assert_eq!(ids(&client, "v1b_s_c").await, "", "nothing was committed");

    // a transaction ended by DDL's implicit commit is not lost
    client.execute_query("BEGIN").await.unwrap();
    client
        .execute_query("INSERT INTO v1b_s_c VALUES (3, 0)")
        .await
        .unwrap();
    client
        .execute_query("CREATE TABLE v1b_s_c2 (a INT)")
        .await
        .unwrap();
    kill_connection(&client).await;
    client
        .execute_query("INSERT INTO v1b_s_c VALUES (4, 0)")
        .await
        .expect("the transaction was already committed by the DDL");
    assert_eq!(ids(&client, "v1b_s_c").await, "3,4");
    client.execute_query("DROP TABLE v1b_s_c2").await.unwrap();

    // a TEMPORARY table does not commit
    client.execute_query("BEGIN").await.unwrap();
    client
        .execute_query("CREATE TEMPORARY TABLE v1b_s_tmp (a INT)")
        .await
        .unwrap();
    kill_connection(&client).await;
    assert!(client.execute_query("SELECT 1").await.is_err());
    client.execute_query("DROP TABLE v1b_s_c").await.unwrap();
}

/// Item 1c: connecting is bounded by 10 s and fails as a connection error
/// (exit 3) — for a refused port, for an address that never answers, and for
/// a reconnect to a server that stopped answering.
#[tokio::test]
async fn a_refused_port_is_a_connection_error_at_once() {
    let info = ConnectionInfo::parse_url("mysql://root@127.0.0.1:1/mysql").unwrap();
    let started = Instant::now();
    let error = match MySqlClient::new(info).await {
        Err(error) => error,
        Ok(_) => panic!("nothing listens on port 1"),
    };
    assert!(
        matches!(error, DatabaseError::ConnectionError(_)),
        "{error:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
}

/// A listener that accepts and never says anything (an address that does not
/// answer, as far as the client can tell).
async fn silent_server() -> (u16, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let task = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((stream, _)) = listener.accept().await {
            held.push(stream);
        }
    });
    (port, task)
}

#[tokio::test]
async fn a_server_that_never_answers_ends_the_connect_after_ten_seconds() {
    let (port, task) = silent_server().await;
    let info = ConnectionInfo::parse_url(&format!("mysql://root@127.0.0.1:{port}/mysql")).unwrap();
    let started = Instant::now();
    let error = match MySqlClient::new(info).await {
        Err(error) => error,
        Ok(_) => panic!("the server never greets"),
    };
    let took = started.elapsed();
    task.abort();
    assert!(
        matches!(error, DatabaseError::ConnectionError(_)),
        "{error:?}"
    );
    assert!(
        took >= Duration::from_secs(9) && took < Duration::from_secs(13),
        "{took:?}"
    );
}

/// A TCP proxy to the live server whose connections can be cut, whose answers
/// can be delayed and whose listener can start swallowing new ones.
struct Proxy {
    port: u16,
    cut: std::sync::Arc<tokio::sync::Notify>,
    silent: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Milliseconds every answer of the server is held back
    delay_ms: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

async fn proxy_to(target: String) -> Proxy {
    use std::sync::atomic::Ordering;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let cut = std::sync::Arc::new(tokio::sync::Notify::new());
    let silent = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let delay_ms = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let (cut_task, silent_task, delay_task) = (cut.clone(), silent.clone(), delay_ms.clone());
    tokio::spawn(async move {
        while let Ok((client, _)) = listener.accept().await {
            let cut = cut_task.clone();
            let silent = silent_task.clone();
            let delay = delay_task.clone();
            let target = target.clone();
            tokio::spawn(async move {
                if silent.load(Ordering::Relaxed) {
                    cut.notified().await;
                    return;
                }
                let Ok(server) = tokio::net::TcpStream::connect(&target).await else {
                    return;
                };
                let (mut client_read, mut client_write) = client.into_split();
                let (mut server_read, mut server_write) = server.into_split();
                let up = tokio::io::copy(&mut client_read, &mut server_write);
                let down = async {
                    let mut buffer = [0u8; 16 * 1024];
                    loop {
                        let n = server_read.read(&mut buffer).await?;
                        if n == 0 {
                            break;
                        }
                        let held = delay.load(Ordering::Relaxed);
                        if held > 0 {
                            tokio::time::sleep(Duration::from_millis(held)).await;
                        }
                        client_write.write_all(&buffer[..n]).await?;
                    }
                    Ok::<(), std::io::Error>(())
                };
                tokio::select! {
                    _ = up => {}
                    _ = down => {}
                    _ = cut.notified() => {}
                }
            });
        }
    });
    Proxy {
        port,
        cut,
        silent,
        delay_ms,
    }
}

/// A reconnect to a server that stopped answering gives up after 10 s as a
/// connection error, and the session works again once the server is back.
#[tokio::test]
async fn live_a_reconnect_is_bounded_and_the_session_recovers() {
    let _live = LIVE.lock().await;
    let Some(url) = live_url() else {
        eprintln!("skipping: MYSQL_URL is not set");
        return;
    };
    let info = ConnectionInfo::parse_url(&url).unwrap();
    let target = format!(
        "{}:{}",
        info.host.as_deref().unwrap_or("127.0.0.1"),
        info.port.unwrap_or(3306)
    );
    let proxy = proxy_to(target).await;
    let through = format!(
        "mysql://{}@127.0.0.1:{}/{}",
        info.username.as_deref().unwrap_or("root"),
        proxy.port,
        info.database.as_deref().unwrap_or("mysql")
    );
    let client = client_for(&through).await;
    assert_eq!(scalar(&client, "SELECT 1").await, "1");

    proxy
        .silent
        .store(true, std::sync::atomic::Ordering::Relaxed);
    proxy.cut.notify_waiters();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let started = Instant::now();
    let error = client
        .execute_query("SELECT 2")
        .await
        .expect_err("the server does not answer");
    let took = started.elapsed();
    assert!(
        matches!(error, DatabaseError::ConnectionError(_)),
        "{error:?}"
    );
    assert!(
        took >= Duration::from_secs(9) && took < Duration::from_secs(20),
        "{took:?}"
    );

    proxy
        .silent
        .store(false, std::sync::atomic::Ordering::Relaxed);
    proxy.cut.notify_waiters();
    assert_eq!(scalar(&client, "SELECT 3").await, "3");
}

/// The tables of the database the session is in now.
async fn table_names(client: &MySqlClient) -> Vec<String> {
    let mut tables = client
        .get_metadata_provider()
        .get_tables(None)
        .await
        .unwrap();
    tables.sort();
    tables
}

/// Round 4, item 1: sqlx cached a prepared statement per statement text, and
/// the server binds it to the database that was selected when it was
/// prepared, so the same text after `USE` or `\c` ran in the OLD database
/// (writes landed there, reads and `\dt` listed it). The same text before and
/// after, writes, reads and metadata.
#[tokio::test]
async fn live_the_same_text_after_use_or_a_database_switch_means_the_new_database() {
    let _live = LIVE.lock().await;
    let Some(mut client) = live("").await else {
        eprintln!("skipping: MYSQL_URL is not set");
        return;
    };
    let original = scalar(&client, "SELECT DATABASE()").await;
    for sql in [
        "DROP DATABASE IF EXISTS v1b_s_c1",
        "DROP DATABASE IF EXISTS v1b_s_c2",
        "CREATE DATABASE v1b_s_c1",
        "CREATE DATABASE v1b_s_c2",
        "CREATE TABLE v1b_s_c1.t (id INT)",
        "CREATE TABLE v1b_s_c1.only_c1 (id INT)",
        "CREATE TABLE v1b_s_c2.t (id INT)",
    ] {
        client.execute_query(sql).await.unwrap();
    }
    let insert = "INSERT INTO t VALUES (1)";
    let count = "SELECT count(*) FROM t";

    client.execute_query("USE v1b_s_c1").await.unwrap();
    client.execute_query(insert).await.unwrap();
    assert_eq!(scalar(&client, count).await, "1");
    assert_eq!(table_names(&client).await, ["only_c1", "t"]);
    assert_eq!(scalar(&client, "SELECT DATABASE()").await, "v1b_s_c1");

    // `USE`: the very same texts, in the other database
    client.execute_query("USE v1b_s_c2").await.unwrap();
    assert_eq!(scalar(&client, count).await, "0", "c2 is still empty");
    client.execute_query(insert).await.unwrap();
    client.execute_query(insert).await.unwrap();
    assert_eq!(scalar(&client, count).await, "2");
    assert_eq!(table_names(&client).await, ["t"], "the listing is c2's");
    assert_eq!(
        scalar(&client, "SELECT count(*) FROM v1b_s_c1.t").await,
        "1",
        "nothing was written to c1"
    );

    // `\c`: again the same texts, back in the first
    client.connect_to_database("v1b_s_c1").await.unwrap();
    assert_eq!(scalar(&client, count).await, "1");
    client.execute_query(insert).await.unwrap();
    assert_eq!(scalar(&client, count).await, "2");
    assert_eq!(table_names(&client).await, ["only_c1", "t"]);
    client.connect_to_database("v1b_s_c2").await.unwrap();
    assert_eq!(scalar(&client, count).await, "2");
    assert_eq!(table_names(&client).await, ["t"]);
    assert_eq!(
        scalar(&client, "SELECT count(*) FROM v1b_s_c1.t").await,
        "2"
    );

    client.connect_to_database(&original).await.unwrap();
    client
        .execute_query("DROP DATABASE v1b_s_c1")
        .await
        .unwrap();
    client
        .execute_query("DROP DATABASE v1b_s_c2")
        .await
        .unwrap();
}

/// Round 4, items 4 and 5: every way MySQL is told to open a transaction
/// counts, however it is spelled (a `#` comment first, an executable comment,
/// `SET autocommit` with a quoted value, `COMMIT AND CHAIN`).
#[tokio::test]
async fn live_every_spelling_of_an_open_transaction_is_one_when_the_connection_is_lost() {
    let _live = LIVE.lock().await;
    let Some(client) = live("").await else {
        eprintln!("skipping: MYSQL_URL is not set");
        return;
    };
    fresh_table(&client, "v1b_s_spell").await;
    for opener in [
        "# keep this\nBEGIN",
        "-- keep this\nBEGIN",
        "/* keep this */ BEGIN",
        "/*!50000 START TRANSACTION */",
        "SET autocommit='OFF'",
        "SET autocommit=\"OFF\"",
        "SET autocommit := 0",
    ] {
        client
            .execute_query("DELETE FROM v1b_s_spell")
            .await
            .unwrap();
        client.execute_query(opener).await.unwrap();
        client
            .execute_query("INSERT INTO v1b_s_spell VALUES (1, 0)")
            .await
            .unwrap();
        kill_connection(&client).await;
        let error = client
            .execute_query("INSERT INTO v1b_s_spell VALUES (2, 0)")
            .await
            .expect_err(opener);
        assert!(is_lost_transaction(&error), "[{opener}] {error}");
        assert_eq!(ids(&client, "v1b_s_spell").await, "", "[{opener}]");
    }

    // `COMMIT AND CHAIN` / `ROLLBACK AND CHAIN` open the next transaction
    for ending in ["COMMIT AND CHAIN", "ROLLBACK WORK AND CHAIN"] {
        client
            .execute_query("DELETE FROM v1b_s_spell")
            .await
            .unwrap();
        client.execute_query("BEGIN").await.unwrap();
        client
            .execute_query("INSERT INTO v1b_s_spell VALUES (1, 0)")
            .await
            .unwrap();
        client.execute_query(ending).await.unwrap();
        client
            .execute_query("INSERT INTO v1b_s_spell VALUES (2, 0)")
            .await
            .unwrap();
        kill_connection(&client).await;
        let error = client
            .execute_query("INSERT INTO v1b_s_spell VALUES (3, 0)")
            .await
            .expect_err(ending);
        assert!(is_lost_transaction(&error), "[{ending}] {error}");
        let expected = if ending.starts_with("COMMIT") {
            "1"
        } else {
            ""
        };
        assert_eq!(ids(&client, "v1b_s_spell").await, expected, "[{ending}]");
    }

    // and the plain ones that end the transaction do not
    client
        .execute_query("DELETE FROM v1b_s_spell")
        .await
        .unwrap();
    for ending in ["COMMIT", "COMMIT AND NO CHAIN", "ROLLBACK"] {
        client.execute_query("BEGIN").await.unwrap();
        client.execute_query(ending).await.unwrap();
        kill_connection(&client).await;
        client
            .execute_query("INSERT INTO v1b_s_spell VALUES (9, 0)")
            .await
            .unwrap_or_else(|e| panic!("[{ending}] {e}"));
        client
            .execute_query("DELETE FROM v1b_s_spell")
            .await
            .unwrap();
    }
    client
        .execute_query("DROP TABLE v1b_s_spell")
        .await
        .unwrap();
}

/// Round 4, item 6: a connection replaced while no transaction was open says
/// so once (what is gone with it); one that held a transaction refuses the
/// next statement instead.
#[tokio::test]
async fn live_a_replaced_connection_without_a_transaction_says_what_is_gone() {
    let _live = LIVE.lock().await;
    let Some(client) = live("").await else {
        eprintln!("skipping: MYSQL_URL is not set");
        return;
    };
    assert_eq!(scalar(&client, "SELECT 1").await, "1");
    assert!(client.session.notices().is_empty());
    client.execute_query("SET @v1b = 5").await.unwrap();
    kill_connection(&client).await;
    assert_eq!(scalar(&client, "SELECT @v1b IS NULL").await, "1");
    assert_eq!(client.session.notices(), [session::REPLACED_CONNECTION]);
    // nothing more while the connection stays
    assert_eq!(scalar(&client, "SELECT 2").await, "2");
    assert_eq!(client.session.notices().len(), 1);

    // an open transaction: the refusal is the message, not a notice
    client.execute_query("BEGIN").await.unwrap();
    kill_connection(&client).await;
    let error = client.execute_query("SELECT 3").await.unwrap_err();
    assert!(is_lost_transaction(&error), "{error}");
    assert_eq!(client.session.notices().len(), 1);
}

/// The "has been replaced" notice is for a connection that was replaced: a
/// replacement that fails (here: `USE` of a database that does not exist)
/// announces nothing, and the notice comes with the connection that is
/// finally opened.
#[tokio::test]
async fn live_a_replacement_that_fails_does_not_announce_one() {
    let _live = LIVE.lock().await;
    let Some(client) = live("").await else {
        eprintln!("skipping: MYSQL_URL is not set");
        return;
    };
    assert_eq!(scalar(&client, "SELECT 1").await, "1");
    kill_connection(&client).await;
    let error = client
        .execute_query("USE v1c_no_such_database")
        .await
        .unwrap_err();
    assert!(
        client.session.notices().is_empty(),
        "announced a replacement that did not happen ({error}): {:?}",
        client.session.notices()
    );
    assert_eq!(scalar(&client, "SELECT 2").await, "2");
    assert_eq!(client.session.notices(), [session::REPLACED_CONNECTION]);
}

/// Round 4, item 7: the selected database was dropped and the connection
/// lost: `USE x` and `\c x` open the connection on x straight away, and
/// `CREATE DATABASE` can be run.
#[tokio::test]
async fn live_a_dropped_current_database_does_not_block_leaving_it() {
    let _live = LIVE.lock().await;
    let Some(mut client) = live("").await else {
        eprintln!("skipping: MYSQL_URL is not set");
        return;
    };
    let original = scalar(&client, "SELECT DATABASE()").await;
    for sql in [
        "DROP DATABASE IF EXISTS v1b_s_g1",
        "DROP DATABASE IF EXISTS v1b_s_g2",
        "DROP DATABASE IF EXISTS v1b_s_g3",
        "CREATE DATABASE v1b_s_g1",
        "CREATE DATABASE v1b_s_g2",
        "CREATE DATABASE v1b_s_g3",
    ] {
        client.execute_query(sql).await.unwrap();
    }

    // `USE x`
    client.execute_query("USE v1b_s_g1").await.unwrap();
    client
        .execute_query("DROP DATABASE v1b_s_g1")
        .await
        .unwrap();
    kill_connection(&client).await;
    client.execute_query("USE v1b_s_g2").await.unwrap();
    assert_eq!(scalar(&client, "SELECT DATABASE()").await, "v1b_s_g2");

    // `\c x`
    client
        .execute_query("DROP DATABASE v1b_s_g2")
        .await
        .unwrap();
    kill_connection(&client).await;
    client.connect_to_database("v1b_s_g3").await.unwrap();
    assert_eq!(scalar(&client, "SELECT DATABASE()").await, "v1b_s_g3");

    // `CREATE DATABASE` with the current one gone
    client
        .execute_query("DROP DATABASE v1b_s_g3")
        .await
        .unwrap();
    kill_connection(&client).await;
    client
        .execute_query("CREATE DATABASE v1b_s_g1")
        .await
        .unwrap();
    assert!(
        client
            .session
            .notices()
            .iter()
            .any(|n| n.contains("no longer exists")),
        "{:?}",
        client.session.notices()
    );
    client.execute_query("USE v1b_s_g1").await.unwrap();
    assert_eq!(scalar(&client, "SELECT DATABASE()").await, "v1b_s_g1");
    client.connect_to_database(&original).await.unwrap();
    client
        .execute_query("DROP DATABASE v1b_s_g1")
        .await
        .unwrap();
}

/// Round 4, item 3: a statement cancelled while the connection check (the
/// ping) is in flight leaves its answer on the wire; the next statement must
/// not read it as its own. The proxy holds the answers back so that the
/// cancellation lands in the ping.
#[tokio::test]
async fn live_a_cancel_during_the_ping_does_not_leave_an_answer_for_the_next_statement() {
    let _live = LIVE.lock().await;
    let Some(url) = live_url() else {
        eprintln!("skipping: MYSQL_URL is not set");
        return;
    };
    let info = ConnectionInfo::parse_url(&url).unwrap();
    let target = format!(
        "{}:{}",
        info.host.as_deref().unwrap_or("127.0.0.1"),
        info.port.unwrap_or(3306)
    );
    let proxy = proxy_to(target).await;
    let through = format!(
        "mysql://{}@127.0.0.1:{}/{}",
        info.username.as_deref().unwrap_or("root"),
        proxy.port,
        info.database.as_deref().unwrap_or("mysql")
    );
    let client = client_for(&through).await;
    assert_eq!(scalar(&client, "SELECT 1").await, "1");

    for round in 0..3 {
        proxy
            .delay_ms
            .store(800, std::sync::atomic::Ordering::Relaxed);
        let cancelled = tokio::time::timeout(
            Duration::from_millis(300),
            client.execute_query("SELECT 41"),
        )
        .await;
        assert!(cancelled.is_err(), "round {round}: cut off in the ping");
        proxy
            .delay_ms
            .store(0, std::sync::atomic::Ordering::Relaxed);
        // the held answer arrives now
        tokio::time::sleep(Duration::from_millis(1200)).await;
        assert_eq!(
            scalar(&client, "SELECT 42").await,
            "42",
            "round {round}: the statement got its own answer"
        );
        assert_eq!(scalar(&client, "SELECT 43").await, "43");
    }
}

/// `\d` names the real database (not `default`), `\er` gives the plan whole
/// (not the display placeholder) and an index listing is rows of indexes.
#[tokio::test]
async fn live_table_details_name_the_database_and_the_raw_plan_is_whole() {
    let _live = LIVE.lock().await;
    let Some(client) = live("").await else {
        eprintln!("skipping: MYSQL_URL is not set");
        return;
    };
    fresh_table(&client, "v1l_meta").await;
    let database = scalar(&client, "SELECT DATABASE()").await;

    let details = client
        .get_metadata_provider()
        .get_table_details("v1l_meta", None)
        .await
        .unwrap();
    assert_eq!(details.schema, database);

    let plan = client
        .explain_query_raw("SELECT * FROM v1l_meta")
        .await
        .unwrap();
    assert_eq!(plan[0], ["EXPLAIN"]);
    assert!(
        plan[1][0].starts_with('{') && plan[1][0].ends_with('}'),
        "{}",
        plan[1][0]
    );
    assert!(!plan[1][0].contains("(size:"), "{}", plan[1][0]);
    assert!(serde_json::from_str::<serde_json::Value>(&plan[1][0]).is_ok());

    client.execute_query("DROP TABLE v1l_meta").await.unwrap();
}
