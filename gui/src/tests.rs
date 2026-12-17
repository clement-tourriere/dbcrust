//! End-to-end tests: the real app state and view in Rune's headless
//! runtime, connected to a real SQLite file, driven through the same
//! functions the controls call. Background work lands through `poll`, so
//! each test steps frames until what it waits for has happened.

use crate::app::{self, App};
use crate::query::SaveTarget;
use crate::query::{Outcome, Output};
use crate::settings::saved_queries::{self, Pending};
use crate::tabs::TabKind;
use dbcrust_gui_core::DatabaseType;
use dbcrust_gui_core::dbcrust_app::config::NamedQueryScope;
use dbcrust_gui_core::dbcrust_core::database::ConnectionInfo;
use dbcrust_gui_core::gui_state::{Draft, DraftTarget};
use dbcrust_gui_core::launcher;
use dbcrust_gui_core::{ConnectRequest, GuiError, TabId};
use rune::{Env, Runtime};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub(crate) fn runtime() -> Runtime<App> {
    let mut rt = Runtime::new(
        App::demo(),
        crate::shell::view,
        (1440.0, 900.0),
        Env {
            system_dark: true,
            scale: 1.0,
        },
    );
    rt.poll = Some(app::poll);
    rt.state.tasks.set_waker(Arc::new(|| {}));
    rt.frame(0.0);
    rt
}

/// Step frames until `done` holds (background work is real: give it time).
pub(crate) fn wait(rt: &mut Runtime<App>, what: &str, done: impl Fn(&App) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !done(&rt.state) {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(15));
        rt.frame(1.0 / 60.0);
    }
    rt.frame(1.0 / 60.0);
}

pub(crate) fn sqlite_url(dir: &tempfile::TempDir) -> String {
    let path = dir.path().join("shop.db");
    std::fs::File::create(&path).expect("create the database file");
    format!("sqlite://{}", path.display())
}

/// `gui_state.toml` is one file for every test of the process: the tests that
/// write it, and those that read it back, take turns.
static STATE_FILE: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn state_file() -> std::sync::MutexGuard<'static, ()> {
    STATE_FILE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub(crate) fn connect(rt: &mut Runtime<App>, url: String) -> TabId {
    rt.update(move |s, _| crate::conns::connect(s, ConnectRequest::url(url), "shop.db".into()));
    wait(rt, "the connection", |s| {
        s.conns.len() == 1 && s.conns[0].tables().is_some()
    });
    rt.state.active_tab
}

pub(crate) fn run_all(rt: &mut Runtime<App>, tab: TabId, sql: &str) {
    let sql = sql.to_string();
    rt.update(move |s, tx| {
        s.query_mut(tab).expect("a query tab").set_text(sql);
        crate::query::run::run_all(s, tab, tx);
    });
    wait(rt, "the run", move |s| {
        s.query(tab).is_some_and(|q| !q.is_running())
    });
}

#[test]
fn connecting_opens_a_query_tab_that_runs_a_batch_and_shows_its_last_rows() {
    let dir = tempfile::tempdir().unwrap();
    let mut rt = runtime();
    let tab = connect(&mut rt, sqlite_url(&dir));
    assert!(
        matches!(rt.state.tab(tab).map(|t| &t.kind), Some(TabKind::Query(_))),
        "a connect opens a query tab"
    );

    run_all(
        &mut rt,
        tab,
        "create table customers (id integer primary key, name text, country text);\n\
         insert into customers values (1, 'Ada', 'GB'), (2, 'Grace', NULL), (3, '', 'US');\n\
         select * from customers order by id;",
    );
    let q = rt.state.query(tab).unwrap();
    let Output::Results {
        outcomes,
        failure,
        shown,
        ..
    } = &q.output
    else {
        panic!("results expected, got {:?}", q.output)
    };
    assert!(failure.is_none());
    assert_eq!(outcomes.len(), 3);
    assert_eq!(*shown, 2, "the last statement with rows is in front");
    let Outcome::Rows(rs) = &outcomes[2] else {
        panic!("rows expected")
    };
    assert_eq!(rs.columns, ["id", "name", "country"]);
    assert_eq!(rs.rows[1][2], None, "NULL stays NULL");
    assert_eq!(
        rs.rows[2][1].as_deref(),
        Some(""),
        "and empty text stays empty"
    );
    assert!(q.grid.is_for(rs), "the grid was sized for these rows");
    assert!(!q.is_stale());
    assert!(rt.find("grid").is_some(), "the grid is drawn");

    // The history keeps every statement.
    assert_eq!(rt.state.history.len(), 3);
}

#[test]
fn a_failing_statement_stops_the_batch_and_keeps_what_completed() {
    let dir = tempfile::tempdir().unwrap();
    let mut rt = runtime();
    let tab = connect(&mut rt, sqlite_url(&dir));
    run_all(
        &mut rt,
        tab,
        "create table t (x integer);\nselect nope from t;\nselect 1;",
    );
    let q = rt.state.query(tab).unwrap();
    let Output::Results {
        outcomes, failure, ..
    } = &q.output
    else {
        panic!("results expected, got {:?}", q.output)
    };
    assert_eq!(
        outcomes.len(),
        1,
        "the statement after the error did not run"
    );
    let f = failure.as_ref().expect("the failure is kept");
    assert!(matches!(f.error, GuiError::Query(_)), "{:?}", f.error);
    assert!(f.sql.contains("nope"));

    // Once the text moves on, what is shown is said to be old, under the
    // failure as well.
    rt.update(move |s, _| s.query_mut(tab).unwrap().set_text("select 2;"));
    rt.frame(1.0 / 60.0);
    assert!(rt.find("failure-banner").is_some());
    assert!(rt.find("stale").is_some());

    // A run that produces nothing keeps the results, still marked as coming
    // from the text that made them, and says why above them.
    run_all(&mut rt, tab, "select nope from t;");
    let q = rt.state.query(tab).unwrap();
    assert!(matches!(q.output, Output::Results { .. }), "{:?}", q.output);
    assert!(q.is_stale());
    assert!(q.failed.as_ref().is_some_and(|f| f.sql.contains("nope")));
    assert!(rt.find("failure-banner").is_some());

    // With nothing to keep, a failure is a full error page.
    rt.update(move |s, _| {
        crate::tabs::open_query(s, None, None, String::new());
        let conn = s.conns[0].id;
        let other = s.active_tab;
        s.query_mut(other).unwrap().conn = Some(conn);
    });
    let other = rt.state.active_tab;
    run_all(&mut rt, other, "select nope from t;");
    assert!(matches!(
        rt.state.query(other).unwrap().output,
        Output::Failed(_)
    ));
    assert!(rt.find("error").is_some());
}

#[test]
fn the_explorer_lists_tables_and_describes_one_when_it_opens() {
    let dir = tempfile::tempdir().unwrap();
    let mut rt = runtime();
    let tab = connect(&mut rt, sqlite_url(&dir));
    run_all(
        &mut rt,
        tab,
        "create table orders (id integer primary key, total real not null);",
    );
    let id = rt.state.conns[0].id;
    rt.update(move |s, _| crate::conns::refresh_schema(s, id));
    wait(&mut rt, "the schema", |s| {
        s.conns[0]
            .tables()
            .is_some_and(|t| t.iter().any(|e| e.name == "orders"))
    });

    let entry = rt.state.conns[0]
        .tables()
        .unwrap()
        .iter()
        .find(|e| e.name == "orders")
        .cloned()
        .unwrap();
    let node = format!("c{}|t:{}", id.as_u64(), entry.qualified_name());
    assert!(
        rt.find(&node).is_some(),
        "the table row {node} is in the tree"
    );
    rt.update(move |s, _| crate::tabs::open_table(s, id, entry));
    wait(&mut rt, "the description", |s| {
        s.front().is_some_and(|t| matches!(&t.kind, TabKind::Table(tt) if matches!(tt.described, crate::inspector::Load::Ready(_))))
    });
    let Some(TabKind::Table(tt)) = rt.state.front().map(|t| &t.kind) else {
        panic!()
    };
    let crate::inspector::Load::Ready(d) = &tt.described else {
        panic!()
    };
    assert_eq!(
        d.columns
            .iter()
            .map(|c| c.name.as_str())
            .collect::<Vec<_>>(),
        ["id", "total"]
    );
}

#[test]
fn completion_offers_the_columns_of_the_table_in_the_statement() {
    let dir = tempfile::tempdir().unwrap();
    let mut rt = runtime();
    let tab = connect(&mut rt, sqlite_url(&dir));
    run_all(
        &mut rt,
        tab,
        "create table people (id integer, nickname text);",
    );
    let id = rt.state.conns[0].id;
    rt.update(move |s, _| crate::conns::refresh_schema(s, id));
    wait(&mut rt, "the schema", |s| {
        s.conns[0].tables().is_some_and(|t| !t.is_empty())
    });

    rt.update(move |s, _| {
        let q = s.query_mut(tab).unwrap();
        q.set_text("select nick from people");
        q.editor.set_caret("select nick".len());
        crate::query::completion::open(s, tab);
    });
    wait(&mut rt, "the columns", move |s| {
        s.query(tab)
            .unwrap()
            .completion
            .items
            .iter()
            .any(|c| c.label == "nickname")
    });
    rt.update(move |s, _| crate::query::completion::accept(s, tab, None));
    assert_eq!(
        rt.state.query(tab).unwrap().text(),
        "select nickname from people"
    );
}

#[test]
fn explain_shows_a_plan() {
    let dir = tempfile::tempdir().unwrap();
    let mut rt = runtime();
    let tab = connect(&mut rt, sqlite_url(&dir));
    run_all(&mut rt, tab, "create table t (x integer);");
    rt.update(move |s, tx| {
        s.query_mut(tab)
            .unwrap()
            .set_text("select * from t where x = 1;");
        crate::query::run::explain(s, tab, false, tx);
    });
    wait(&mut rt, "the plan", move |s| {
        s.query(tab).is_some_and(|q| !q.is_running())
    });
    let q = rt.state.query(tab).unwrap();
    assert!(matches!(q.output, Output::Plan(_)), "{:?}", q.output);
    assert!(q.plan.model.is_some());
    assert!(rt.find("plan").is_some());
}

#[test]
fn disconnecting_keeps_the_tab_text_and_reconnecting_binds_it_again() {
    let dir = tempfile::tempdir().unwrap();
    let url = sqlite_url(&dir);
    let mut rt = runtime();
    let tab = connect(&mut rt, url.clone());
    rt.update(move |s, _| s.query_mut(tab).unwrap().set_text("select 42;"));
    let id = rt.state.conns[0].id;
    rt.update(move |s, _| crate::conns::disconnect(s, id));
    rt.frame(1.0 / 60.0);
    let q = rt.state.query(tab).expect("the tab stays");
    assert_eq!(q.conn, None);
    assert_eq!(q.text(), "select 42;");

    rt.update(move |s, _| crate::conns::connect(s, ConnectRequest::url(url), "shop.db".into()));
    wait(&mut rt, "the new connection", |s| s.conns.len() == 1);
    assert!(
        rt.state.query(tab).unwrap().conn.is_some(),
        "the draft bound again"
    );
}

#[test]
fn every_scene_renders() {
    for (name, scene) in crate::scenes::SCENES {
        let mut state = App::demo();
        scene(&mut state);
        let mut rt = Runtime::new(
            state,
            crate::shell::view,
            (1280.0, 800.0),
            Env {
                system_dark: false,
                scale: 1.0,
            },
        );
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);
        assert!(
            rt.find("main").is_some(),
            "scene {name} draws the main panel"
        );
    }
}

#[test]
fn the_form_saves_a_session_without_connecting_and_lists_it() {
    let _file = state_file();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("events.db");
    std::fs::File::create(&path).unwrap();
    let mut rt = runtime();
    let p = path.display().to_string();
    rt.update(move |s, _| {
        crate::home::open_new_form(s);
        let f = &mut s.home.form;
        f.kind = crate::home::form::Kind::Engine(dbcrust_gui_core::DatabaseType::SQLite);
        f.path.replace_text(p);
        f.name.replace_text("events-local".to_string());
        crate::home::form::save(s);
    });
    wait(&mut rt, "the saved session", |s| {
        s.home.sessions.iter().any(|x| x.name == "events-local")
    });
    assert!(rt.state.conns.is_empty(), "saving does not connect");
    let key = dbcrust_gui_core::launcher::session_key("events-local");
    assert_eq!(
        rt.state.home.selected.as_deref(),
        Some(key.as_str()),
        "the saved session is selected"
    );
    assert_eq!(rt.state.home.pane, crate::home::Pane::Details);

    // Connecting it from the list opens it and reuses it the second time.
    let k2 = key.clone();
    rt.update(move |s, _| crate::home::connect_key(s, &k2, None));
    wait(&mut rt, "the connection", |s| s.conns.len() == 1);
    rt.update(move |s, _| crate::home::connect_key(s, &key, None));
    rt.frame(1.0 / 60.0);
    assert_eq!(
        rt.state.conns.len(),
        1,
        "an open connection on the same target is reused"
    );
}

#[test]
fn a_failed_connect_stays_on_its_entry_until_dismissed() {
    let mut rt = runtime();
    rt.update(|s, _| {
        crate::home::open_new_form(s);
        let f = &mut s.home.form;
        f.kind = crate::home::form::Kind::Engine(dbcrust_gui_core::DatabaseType::SQLite);
        f.path
            .replace_text("/nonexistent/dir/missing.db".to_string());
    });
    rt.update(crate::home::form::connect);
    let key = rt.state.home.form.attempt_key();
    let k = key.clone();
    wait(&mut rt, "the failure", move |s| {
        s.home
            .attempt(&k)
            .is_some_and(|a| matches!(a.state, crate::home::attempts::State::Failed { .. }))
    });
    assert!(rt.state.conns.is_empty());
    let k = key.clone();
    rt.update(move |s, _| crate::home::attempts::dismiss(s, &k));
    assert!(rt.state.home.attempt(&key).is_none());
}

#[test]
fn editing_the_form_cancels_the_attempt_it_started() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("old.db");
    std::fs::File::create(&path).unwrap();
    let mut rt = runtime();
    let p = path.display().to_string();
    rt.update(move |s, tx| {
        crate::home::open_new_form(s);
        let f = &mut s.home.form;
        f.kind = crate::home::form::Kind::Engine(dbcrust_gui_core::DatabaseType::SQLite);
        f.path.replace_text(p);
        crate::home::form::connect(s, tx);
        assert_eq!(s.home.attempts.len(), 1);
        s.home.form.path.replace_text("/tmp/new.db".to_string());
        crate::home::form::form_changed(s);
        assert!(s.home.attempts.is_empty(), "the old attempt is retired");
    });
    // Whatever the old attempt still opens is closed, never shown
    let until = Instant::now() + Duration::from_millis(500);
    wait(&mut rt, "the old attempt to finish", |_| {
        Instant::now() > until
    });
    assert!(rt.state.conns.is_empty());
}

/// Save `url` as the session `name` and list it.
fn saved_session(rt: &mut Runtime<App>, name: &str, info: ConnectionInfo) {
    let name = name.to_string();
    rt.update(move |s, _| {
        s.store
            .update_sessions(|config| config.save_session_from_connection_info(&name, &info))
            .expect("save the session");
        crate::home::reload_from_store(s);
    });
}

fn mark_read_only(rt: &mut Runtime<App>, key: String) {
    rt.update(move |s, _| {
        let mut meta = s.home.meta(&key);
        meta.read_only = true;
        crate::home::set_meta(s, meta);
    });
}

#[test]
fn the_palette_connects_entries_with_their_own_preferences() {
    let dir = tempfile::tempdir().unwrap();
    let url = sqlite_url(&dir);
    let mut rt = runtime();
    saved_session(&mut rt, "audit", ConnectionInfo::parse_url(&url).unwrap());
    mark_read_only(&mut rt, launcher::session_key("audit"));
    // A search that hides the entry does not change what the palette opens
    rt.update(|s, _| s.home.search.replace_text("nothing matches this"));
    rt.update(|s, tx| crate::palette::run_label(s, "Connect to audit", tx));
    wait(&mut rt, "the session", |s| s.conns.len() == 1);
    assert!(
        rt.state.conns[0].summary.read_only,
        "the session is read-only"
    );

    // And a recent connection the same way
    let recent = format!("sqlite:///{}", &url["sqlite://".len()..]);
    let added = recent.clone();
    let id = rt.state.conns[0].id;
    rt.update(move |s, _| {
        crate::conns::disconnect(s, id);
        s.store
            .update_recents(|config| {
                config.add_recent_connection(
                    added,
                    "the file".into(),
                    dbcrust_gui_core::DatabaseType::SQLite,
                    true,
                )
            })
            .expect("remember the recent");
        crate::home::reload_from_store(s);
    });
    wait(&mut rt, "the disconnect", |s| s.conns.is_empty());
    // (the store keeps its own spelling of the path on Windows)
    let stored = rt.state.store.recent_connections()[0].url.clone();
    mark_read_only(&mut rt, launcher::recent_key(&stored));
    rt.update(|s, tx| crate::palette::run_label(s, "Connect to the file", tx));
    wait(&mut rt, "the recent connection", |s| s.conns.len() == 1);
    assert!(
        rt.state.conns[0].summary.read_only,
        "the recent is read-only"
    );
}

#[test]
fn a_docker_session_finds_its_open_connection() {
    let mut rt = runtime();
    let target = dbcrust_gui_core::dbcrust_docker::docker::DockerTarget::parse("docker://pg")
        .expect("a container");
    saved_session(&mut rt, "local-pg", target.to_connection_info());
    let pin = launcher::current_docker_pin();
    assert!(pin.is_some(), "the current Docker context resolves");
    let id = dbcrust_gui_core::ConnectionId::next();
    rt.update(move |s, _| {
        // As a live connection records it: with the daemon it went through
        let identity = launcher::TargetIdentity::container("pg", pin.as_deref());
        let summary = dbcrust_gui_core::types::ConnectionSummary {
            id,
            db_type: dbcrust_gui_core::DatabaseType::PostgreSQL,
            database: String::new(),
            host: "pg".into(),
            port: 5432,
            user: String::new(),
            display_url: "docker://pg".into(),
            label: "pg".into(),
            session_name: None,
            read_only: false,
            query_scope: None,
        };
        crate::conns::register(s, None, summary, Some(identity), None);
        crate::tabs::show_home(s);
        crate::home::connect_key(s, &launcher::session_key("local-pg"), None);
    });
    wait(&mut rt, "the open connection's tab", |s| {
        !matches!(s.tab(s.active_tab).map(|t| &t.kind), Some(TabKind::Home))
            || !s.home.attempts.is_empty()
    });
    assert!(rt.state.home.attempts.is_empty(), "no second connection");
}

#[test]
fn a_setting_applies_in_memory_at_once() {
    let mut rt = runtime();
    rt.update(|s, _| {
        crate::settings::ensure_loaded(s);
        crate::settings::set(s, "default_limit", "250");
    });
    assert_eq!(rt.state.store.read(|c| c.default_limit), 250);
    assert!(rt.state.settings.save_due.is_some(), "a save is scheduled");
    rt.update(|s, _| crate::settings::set(s, "default_limit", "not a number"));
    assert!(
        rt.state.settings.errors.contains_key("default_limit"),
        "an invalid value is reported"
    );
    assert_eq!(
        rt.state.store.read(|c| c.default_limit),
        250,
        "and changes nothing"
    );
}

#[test]
fn a_query_saved_by_name_binds_the_tab_and_shows_in_the_manager() {
    let dir = tempfile::tempdir().unwrap();
    let mut rt = runtime();
    let tab = connect(&mut rt, sqlite_url(&dir));
    rt.update(move |s, _| {
        s.query_mut(tab).unwrap().set_text("select 1 as one;");
        crate::files::save_named(
            s,
            tab,
            "one".into(),
            dbcrust_gui_core::dbcrust_app::config::NamedQueryScope::Global,
        )
        .unwrap();
    });
    wait(&mut rt, "the saved query", move |s| {
        s.query(tab).is_some_and(|q| q.target.is_some())
    });
    let q = rt.state.query(tab).unwrap();
    assert!(
        matches!(&q.target, Some(crate::query::SaveTarget::Saved { name, .. }) if name == "one")
    );
    assert!(!q.is_modified());
    rt.update(move |s, _| s.query_mut(tab).unwrap().set_text("select 2;"));
    assert!(
        rt.state.query(tab).unwrap().is_modified(),
        "an edit marks the tab modified"
    );
    rt.update(|s, _| crate::settings::saved_queries::ensure(s));
    assert!(rt.state.settings.saved.all.iter().any(|q| q.name == "one"));
}

#[test]
fn renaming_a_tab_keeps_focus_until_return_and_a_blank_title_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let mut rt = runtime();
    let tab = connect(&mut rt, sqlite_url(&dir));
    rt.update(move |s, _| crate::tabs::start_rename(s, tab));
    for _ in 0..5 {
        rt.frame(1.0 / 60.0);
    }
    assert!(
        rt.state.query(tab).unwrap().renaming.is_some(),
        "the rename field stays open"
    );
    rt.update(move |s, _| {
        let q = s.query_mut(tab).unwrap();
        q.renaming.as_mut().unwrap().replace_text("Weekly report");
        crate::tabs::commit_rename(s, tab);
    });
    assert_eq!(rt.state.query(tab).unwrap().title, "Weekly report");
    rt.update(move |s, _| {
        crate::tabs::start_rename(s, tab);
        s.query_mut(tab)
            .unwrap()
            .renaming
            .as_mut()
            .unwrap()
            .replace_text("   ");
        crate::tabs::commit_rename(s, tab);
    });
    assert_eq!(rt.state.query(tab).unwrap().title, "Weekly report");
}

/// The window's life: close, hide, come back, quit — through the hooks
/// `main` registers.
#[rstest::rstest]
#[case::selection_ends_in_a_multibyte_character("select 'x' é")]
#[case::multibyte_lines("select 1,\n'日本' as café")]
fn the_run_button_survives_multibyte_selections(#[case] sql: &str) {
    let mut rt = runtime();
    let sql = sql.to_string();
    rt.update(move |s, _| {
        crate::tabs::open_query(s, None, None, sql.clone());
        let tab = s.active_tab;
        let q = s.query_mut(tab).expect("a query tab");
        q.editor.set_selection(0, sql.len());
        let q = s.query(tab).expect("a query tab");
        let target = crate::query::run::target(s, q);
        assert_eq!(target.label, "Run selection");
    });
}

#[test]
fn the_explorer_tree_is_laid_out_again_only_when_it_changes() {
    let dir = tempfile::tempdir().expect("a directory");
    let mut rt = runtime();
    let tab = connect(&mut rt, sqlite_url(&dir));
    run_all(&mut rt, tab, "CREATE TABLE users (id INTEGER PRIMARY KEY);");
    let conn = rt.state.conns[0].id;
    rt.update(move |s, _| crate::conns::refresh_schema(s, conn));
    wait(&mut rt, "the tables", |s| {
        s.conns[0].tables().is_some_and(|t| !t.is_empty())
    });
    let ids = |s: &App| -> Vec<String> {
        let (nodes, _) = crate::explorer::tree(s);
        nodes.iter().map(|n| n.id.clone()).collect()
    };
    let (first, version) = crate::explorer::tree(&rt.state);
    let (again, _) = crate::explorer::tree(&rt.state);
    assert!(std::rc::Rc::ptr_eq(&first, &again));

    // Opening the table, then its description arriving.
    let table = ids(&rt.state)
        .into_iter()
        .find(|id| id.ends_with("|t:main.users"))
        .unwrap_or_else(|| panic!("the table's row in {:?}", ids(&rt.state)));
    let row = table.clone();
    let entry = rt.state.conns[0].tables().expect("tables")[0].clone();
    let key = dbcrust_gui_core::schema::describe_name(&rt.state.conns[0].summary.db_type, &entry);
    let asked = key.clone();
    rt.update(move |s, _| {
        s.explorer.open.insert(row);
        crate::conns::describe(s, conn, &asked, false);
    });
    assert!(ids(&rt.state).contains(&format!("{table}|loading")));
    wait(&mut rt, "the columns", |s| {
        s.conns[0].details(&key).is_some()
    });
    assert!(ids(&rt.state).contains(&format!("{table}|col:id")));
    assert_ne!(crate::explorer::tree(&rt.state).1, version);

    rt.update(|s, _| s.explorer.filter.replace_text("nothing like it"));
    assert!(ids(&rt.state).iter().any(|id| id.ends_with("|note")));
}

#[test]
fn a_large_buffer_is_highlighted_once_per_text() {
    let mut rt = runtime();
    let line = "SELECT id, name, 'a note' FROM customers WHERE total > 100; -- kept\n";
    let sql = line.repeat((1 << 20) / line.len());
    rt.update(move |s, _| {
        crate::tabs::open_query(s, None, None, sql);
    });
    let tab = rt.state.active_tab;
    let drawn = |rt: &Runtime<App>| {
        let q = rt.state.query(tab).expect("a query tab");
        q.drawing.borrow().clone().expect("drawn")
    };
    let t0 = Instant::now();
    rt.frame(1.0 / 60.0);
    let first = t0.elapsed();
    let made = drawn(&rt);
    let t0 = Instant::now();
    rt.frame(1.0 / 60.0);
    eprintln!(
        "1 MiB editor frame: first {first:?}, unchanged text {:?}",
        t0.elapsed()
    );
    assert!(std::rc::Rc::ptr_eq(&made, &drawn(&rt)));
    rt.update(move |s, _| s.query_mut(tab).expect("a query tab").editor.insert("x"));
    rt.frame(1.0 / 60.0);
    assert!(!std::rc::Rc::ptr_eq(&made, &drawn(&rt)));
}

#[test]
fn completion_closes_when_the_editor_loses_the_focus() {
    let dir = tempfile::tempdir().expect("a directory");
    let mut rt = runtime();
    let tab = connect(&mut rt, sqlite_url(&dir));
    rt.update(move |s, _| {
        s.query_mut(tab)
            .expect("a query tab")
            .set_text("sel".to_string());
        crate::query::completion::open(s, tab);
    });
    rt.frame(1.0 / 60.0);
    let open = |rt: &Runtime<App>| rt.state.query(tab).expect("a query tab").completion.open;
    assert!(open(&rt));
    rt.update(|s, _| crate::explorer::focus_filter(s));
    rt.update(move |s, _| s.query_mut(tab).expect("a query tab").editor.focused = false);
    rt.frame(1.0 / 60.0);
    rt.frame(1.0 / 60.0);
    assert!(!open(&rt));
}

#[test]
fn a_save_that_lands_late_does_not_rebind_a_moved_on_tab() {
    use crate::query::SaveTarget;
    let dir = tempfile::tempdir().expect("a directory");
    let path = dir.path().join("first.sql");
    let elsewhere = SaveTarget::File(dir.path().join("second.sql"));
    let mut rt = runtime();
    let target = path.clone();
    rt.update(move |s, tx| {
        crate::tabs::open_query(s, None, None, "select 1;".to_string());
        let tab = s.active_tab;
        s.query_mut(tab).expect("a query tab").target = Some(SaveTarget::File(target));
        crate::files::save(s, tx);
    });
    let tab = rt.state.active_tab;
    // Bound elsewhere before the write's answer is handled.
    let moved = elsewhere.clone();
    rt.update(move |s, _| s.query_mut(tab).expect("a query tab").target = Some(moved));
    wait(&mut rt, "the answer", |s| {
        s.notices
            .items()
            .iter()
            .any(|n| n.title == "Saved first.sql")
    });
    let q = rt.state.query(tab).expect("a query tab");
    assert_eq!(q.target, Some(elsewhere));
    assert_eq!(q.saved_text, None);
}

#[test]
fn the_tray_never_shows_an_address() {
    use dbcrust_gui_core::store::{RecentEntry, SessionEntry};
    let mut rt = runtime();
    rt.update(|s, _| {
        s.home.sessions = ["shop@db.example.com", "shop@staging.example.com", "Prod"]
            .map(|name| SessionEntry {
                name: name.into(),
                target: "app@db.example.com:5432/shop".into(),
                db_type: dbcrust_gui_core::DatabaseType::PostgreSQL,
                user: "app".into(),
                database: "shop".into(),
            })
            .into();
        let url = "postgres://app:se%2Fcret@db.example.com";
        s.home.recents = vec![RecentEntry {
            display_name: "app@db.example.com".into(),
            url: url.into(),
            db_type: dbcrust_gui_core::DatabaseType::PostgreSQL,
            timestamp: Default::default(),
            connection: dbcrust_gui_core::dbcrust_app::config::RecentConnection {
                connection_url: url.into(),
                display_name: "app@db.example.com".into(),
                timestamp: Default::default(),
                database_type: dbcrust_gui_core::DatabaseType::PostgreSQL,
                success: true,
                options: Default::default(),
            },
        }];
    });
    let shown = format!(
        "{:?}",
        crate::tray::model::build_menu(&crate::tray::snapshot(&rt.state))
    );
    let labels: Vec<&str> = shown
        .split("label: \"")
        .skip(1)
        .filter_map(|part| part.split('"').next())
        .collect();
    assert!(
        labels.contains(&"Prod") && labels.contains(&"shop (2)"),
        "{labels:?}"
    );
    assert!(
        labels
            .iter()
            .all(|l| !l.contains('@') && !l.contains("example.com") && !l.contains("cret")),
        "{labels:?}"
    );
}

mod window {
    use super::*;
    use crate::dialogs::{Confirm, ConfirmAction, Dialog};
    use crate::lifecycle;
    use crate::query::{RunKind, Running};
    use crate::tray::model::{HOST_GRACE, HostGrace, TrayCommand};
    use rstest::rstest;
    use rune::{CloseResponse, Key, KeyEvent, QuitReason, QuitResponse};
    use std::sync::atomic::AtomicBool;

    /// A tray something draws (`TrayState::stand_in`).
    const SHOWN: Option<Option<bool>> = Some(Some(true));

    fn window(tray: Option<Option<bool>>) -> Runtime<App> {
        let app = rune::App::new(crate::spec());
        let handle = app.handle();
        let mut rt = crate::lifecycle_hooks(app).headless_runtime(
            (1440.0, 900.0),
            Env {
                system_dark: true,
                scale: 1.0,
            },
        );
        rt.state.handle = Some(handle);
        rt.state.tray.stand_in = tray;
        rt.frame(0.0);
        rt
    }

    /// The same, past the one-time question.
    fn explained() -> Runtime<App> {
        let mut rt = window(SHOWN);
        rt.update(|s, _| s.prefs.change(|g| g.tray_notice_shown = true));
        rt
    }

    fn draft(rt: &mut Runtime<App>, sql: &str) -> TabId {
        let sql = sql.to_string();
        rt.update(move |s, _| {
            crate::tabs::open_query(s, None, None, sql);
        });
        rt.state.active_tab
    }

    /// A statement that never ends, without a backend.
    fn running(rt: &mut Runtime<App>) -> TabId {
        let tab = draft(rt, "select pg_sleep(60);");
        rt.update(move |s, _| {
            s.query_mut(tab).expect("a query tab").running = Some(Running {
                kind: RunKind::Statements,
                started: Instant::now(),
                requests: Vec::new(),
                done: 0,
                total: 1,
                cancel_requested: false,
                stop: Arc::new(AtomicBool::new(false)),
                conn: dbcrust_gui_core::ConnectionId::next(),
            });
        });
        tab
    }

    #[test]
    fn a_running_tab_keeps_its_connection() {
        let mut rt = explained();
        let tab = running(&mut rt);
        rt.update(move |s, _| {
            let q = s.query_mut(tab).expect("a query tab");
            let other = dbcrust_gui_core::ConnectionId::next();
            assert!(!q.switch_connection(other, None));
            assert_eq!(q.conn, None);
            q.running = None;
            assert!(q.switch_connection(other, None));
            assert_eq!(q.conn, Some(other));
        });
    }

    #[test]
    fn quitting_waits_for_a_file_being_written() {
        let dir = tempfile::tempdir().expect("a directory");
        let path = dir.path().join("q.sql");
        let mut rt = explained();
        let write = rt.state.writes.file(&path);
        let writer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            write.run(|| "select 1;".into());
        });
        rt.update(lifecycle::request_quit);
        assert!(rt.state.quitting);
        assert_eq!(
            std::fs::read_to_string(&path).expect("written"),
            "select 1;"
        );
        writer.join().expect("the writer");
    }

    /// Run `action` while another writer holds the store for a moment, so
    /// that its write is still pending, then quit at once. `action` must not
    /// need the store on this thread, or nothing is pending. Look at what the
    /// quit left behind before joining the holder: after that, a write it did
    /// not wait for has had the time to land anyway.
    fn quit_during(
        rt: &mut Runtime<App>,
        action: impl FnOnce(&mut App, &mut rune::Tx),
    ) -> std::thread::JoinHandle<()> {
        let store = rt.state.store.clone();
        let (locked, is_locked) = std::sync::mpsc::channel();
        let writer = std::thread::spawn(move || {
            store.update(|_| {
                locked.send(()).expect("the test waits");
                std::thread::sleep(Duration::from_millis(500));
            })
        });
        is_locked.recv().expect("the store is held");
        rt.update(action);
        rt.update(lifecycle::request_quit);
        writer
    }

    /// A query tab bound to the saved query `key`, holding `sql`.
    fn bound_tab(s: &mut App, key: &str, sql: &str) {
        crate::tabs::open_query(s, None, None, sql.to_string());
        let tab = s.active_tab;
        s.query_mut(tab).expect("a query tab").target = Some(SaveTarget::Saved {
            key: key.into(),
            name: "alpha".into(),
        });
    }

    fn save_command(s: &mut App, tx: &mut rune::Tx) {
        crate::commands::run(s, crate::commands::Command::SaveQuery, tx);
    }

    #[rstest]
    #[case::save_in_a_tab(
        |s: &mut App| bound_tab(s, "global::alpha", "SELECT 9"),
        save_command,
        "global::alpha",
        Some("SELECT 9")
    )]
    #[case::save_as(
        |s: &mut App| {
            crate::tabs::open_query(s, None, None, "SELECT 5".into());
        },
        |s: &mut App, _: &mut rune::Tx| {
            let tab = s.active_tab;
            crate::files::save_named(s, tab, "gamma".into(), NamedQueryScope::Global)
                .expect("a free name");
        },
        "global::gamma",
        Some("SELECT 5")
    )]
    #[case::save_in_the_manager(
        |s: &mut App| {
            let draft = s.settings.saved.editing.as_mut().expect("an editor");
            draft.sql.replace_text("SELECT 7".to_string());
        },
        save_command,
        "global::alpha",
        Some("SELECT 7")
    )]
    #[case::delete(
        |_: &mut App| {},
        |s: &mut App, _: &mut rune::Tx| saved_queries::delete(s, "global::alpha".into()),
        "global::alpha",
        None
    )]
    fn quitting_waits_for_a_saved_query_write(
        #[case] setup: fn(&mut App),
        #[case] write: fn(&mut App, &mut rune::Tx),
        #[case] key: &str,
        #[case] stored: Option<&str>,
    ) {
        let mut rt = saved_queries_page();
        rt.update(move |s, _| setup(s));
        let writer = quit_during(&mut rt, write);
        let now = rt.state.store.saved_query(key).map(|q| q.query);
        assert!(rt.state.quitting);
        assert_eq!(now.as_deref(), stored);
        writer.join().expect("the writer");
    }

    #[test]
    fn a_saved_query_that_could_not_be_written_is_said_before_quitting() {
        let mut rt = saved_queries_page();
        rt.update(|s, _| bound_tab(s, "global::gone", "SELECT 9"));
        let writer = quit_during(&mut rt, save_command);
        assert!(!rt.state.quitting);
        assert!(asks(&rt.state, &ConfirmAction::QuitAnyway { running: 0 }));
        writer.join().expect("the writer");
    }

    #[test]
    fn a_file_that_could_not_be_written_is_said_before_quitting() {
        let dir = tempfile::tempdir().expect("a directory");
        let mut rt = explained();
        rt.state
            .writes
            .file(&dir.path().join("no/such/q.sql"))
            .run(String::new);
        rt.update(lifecycle::request_quit);
        assert!(!rt.state.quitting);
        assert!(asks(&rt.state, &ConfirmAction::QuitAnyway { running: 0 }));
    }

    #[test]
    fn a_later_manager_change_waits_for_an_earlier_tab_save() {
        let mut rt = saved_queries_page();
        // A change asked for before these, still in hand
        let earlier = rt.state.writes.query();
        rt.update(|s, tx| {
            bound_tab(s, "global::alpha", "SELECT 9");
            save_command(s, tx);
            saved_queries::delete(s, "global::alpha".into());
        });
        std::thread::sleep(Duration::from_millis(200));
        let held = rt.state.store.saved_query("global::alpha").map(|q| q.query);
        assert_eq!(held.as_deref(), Some("SELECT $1"), "nothing overtakes");
        drop(earlier);
        wait(&mut rt, "both changes", |s| {
            !s.settings.saved.saving && s.notices.items().iter().any(|n| n.title == "Saved “alpha”")
        });
        assert!(
            rt.state.store.saved_query("global::alpha").is_none(),
            "the delete was asked last"
        );
    }

    #[test]
    fn a_named_save_that_lands_late_does_not_rebind_a_moved_on_tab() {
        let mut rt = explained();
        let tab = draft(&mut rt, "select 1;");
        let earlier = rt.state.writes.query();
        let elsewhere = SaveTarget::File("/nowhere/other.sql".into());
        let moved = elsewhere.clone();
        rt.update(move |s, _| {
            crate::files::save_named(s, tab, "late".into(), NamedQueryScope::Global)
                .expect("a free name");
            s.query_mut(tab).expect("a query tab").target = Some(moved);
        });
        drop(earlier);
        wait(&mut rt, "the answer", |s| {
            s.notices.items().iter().any(|n| n.title == "Saved “late”")
        });
        assert_eq!(rt.state.query(tab).unwrap().target, Some(elsewhere));
    }

    #[test]
    fn a_save_asked_before_a_restored_file_was_read_wins() {
        let dir = tempfile::tempdir().expect("a directory");
        let path = dir.path().join("report.sql");
        std::fs::write(&path, "select 1").expect("a file");
        let mut rt = explained();
        let earlier = rt.state.writes.query();
        rt.update(move |s, _| {
            s.prefs.state.restore_drafts = true;
            s.prefs.state.drafts = vec![super::draft("select 2", DraftTarget::File { path })];
            crate::tabs::restore_drafts(s);
            let tab = s.tabs.last().expect("the restored tab").id;
            s.active_tab = tab;
            crate::files::save_named(s, tab, "instead".into(), NamedQueryScope::Global)
                .expect("a free name");
        });
        let tab = rt.state.active_tab;
        wait(&mut rt, "the file", move |s| {
            s.query(tab).is_some_and(|q| q.pending_file.is_none())
        });
        drop(earlier);
        wait(&mut rt, "the answer", |s| {
            s.notices
                .items()
                .iter()
                .any(|n| n.title == "Saved “instead”")
        });
        let target = &rt.state.query(tab).unwrap().target;
        assert!(
            matches!(target, Some(SaveTarget::Saved { name, .. }) if name == "instead"),
            "{target:?}"
        );
    }

    #[test]
    fn a_quit_during_save_as_does_not_leave_the_draft_bound_to_the_old_place() {
        let mut rt = explained();
        rt.update(|s, _| {
            s.prefs.state.restore_drafts = true;
            crate::tabs::open_query(s, None, None, "select 42".into());
            let tab = s.active_tab;
            s.query_mut(tab).expect("a query tab").target =
                Some(SaveTarget::File("/nowhere/a.sql".into()));
        });
        let writer = quit_during(&mut rt, |s, _| {
            let tab = s.active_tab;
            crate::files::save_named(s, tab, "other place".into(), NamedQueryScope::Global)
                .expect("a free name");
        });
        assert!(rt.state.quitting);
        let drafts = &rt.state.prefs.state.drafts;
        let kept = drafts.iter().find(|d| d.sql == "select 42").expect("kept");
        assert_eq!(kept.target, None);
        writer.join().expect("the writer");
    }

    #[test]
    fn a_second_quit_does_not_get_past_the_question() {
        let dir = tempfile::tempdir().expect("a directory");
        let mut rt = explained();
        rt.state
            .writes
            .file(&dir.path().join("no/such/q.sql"))
            .run(String::new);
        rt.update(lifecycle::request_quit);
        assert!(asks(&rt.state, &ConfirmAction::QuitAnyway { running: 0 }));
        rt.update(lifecycle::request_quit);
        assert!(!rt.state.quitting);
        assert_eq!(rt.request_quit(QuitReason::User), QuitResponse::Defer);
        rt.update(|s, tx| crate::tray::perform(s, TrayCommand::Quit, tx));
        assert!(!rt.state.quitting);
        assert!(asks(&rt.state, &ConfirmAction::QuitAnyway { running: 0 }));
        rt.update(crate::dialogs::confirm);
        assert!(rt.state.quitting);
    }

    fn edit_sql(s: &mut App, sql: &str) {
        let draft = s.settings.saved.editing.as_mut().expect("an editor");
        draft.sql.replace_text(sql.to_string());
    }

    #[test]
    fn a_save_pressed_during_a_save_is_done_after_it() {
        let mut rt = saved_queries_page();
        let earlier = rt.state.writes.query();
        rt.update(|s, tx| {
            edit_sql(s, "SELECT 7");
            save_command(s, tx);
            edit_sql(s, "SELECT 8");
            save_command(s, tx);
        });
        // Typed after the second ⌘S: not part of it
        rt.update(|s, _| edit_sql(s, "SELECT 9"));
        drop(earlier);
        wait(&mut rt, "both saves", |s| !s.settings.saved.saving);
        let stored = rt.state.store.saved_query("global::alpha").map(|q| q.query);
        assert_eq!(stored.as_deref(), Some("SELECT 8"));
    }

    #[test]
    fn quitting_with_unsaved_saved_query_edits_asks_first() {
        let mut rt = saved_queries_page();
        rt.update(|s, _| edit_sql(s, "SELECT 8"));
        rt.update(lifecycle::request_quit);
        assert!(!rt.state.quitting);
        assert!(asks(
            &rt.state,
            &ConfirmAction::QuitWithoutEdits { running: 0 }
        ));
        rt.update(crate::dialogs::confirm);
        assert!(rt.state.quitting);
    }

    #[test]
    fn going_back_to_the_stored_text_during_a_save_is_an_edit() {
        let mut rt = saved_queries_page();
        let earlier = rt.state.writes.query();
        rt.update(|s, tx| {
            let stored = s
                .settings
                .saved
                .editing
                .as_ref()
                .map(|d| d.sql.text.clone());
            edit_sql(s, "SELECT 8");
            save_command(s, tx);
            edit_sql(s, &stored.expect("an edited query"));
            lifecycle::request_quit(s, tx);
        });
        assert!(asks(
            &rt.state,
            &ConfirmAction::QuitWithoutEdits { running: 0 }
        ));
        drop(earlier);
    }

    #[test]
    fn saving_a_session_over_an_existing_name_asks_first() {
        let dir = tempfile::tempdir().expect("a directory");
        let url = sqlite_url(&dir);
        let mut rt = explained();
        connect(&mut rt, url.clone());
        saved_session(&mut rt, "taken", ConnectionInfo::parse_url(&url).unwrap());
        let id = rt.state.conns[0].id;
        rt.update(move |s, _| {
            s.dialog = Some(Dialog::SaveSession {
                conn: id,
                name: rune::TextEdit::new("taken"),
                error: None,
            });
            crate::dialogs::submit_session(s);
        });
        assert!(asks(
            &rt.state,
            &ConfirmAction::ReplaceSession(id, "taken".into())
        ));
        assert_eq!(rt.state.conns[0].summary.session_name, None);
    }

    #[test]
    fn quitting_waits_for_a_session_being_saved() {
        let _file = state_file();
        let dir = tempfile::tempdir().expect("a directory");
        let mut rt = explained();
        connect(&mut rt, sqlite_url(&dir));
        let id = rt.state.conns[0].id;
        // Read-only so far: the writable connection's label lands with it
        mark_read_only(&mut rt, launcher::session_key("saved-at-quit"));
        let writer = quit_during(&mut rt, move |s, _| {
            crate::conns::save_session(s, id, "saved-at-quit".into());
        });
        // Settled by the quit itself: no frame came after it
        let key = launcher::session_key("saved-at-quit");
        assert!(!rt.state.home.meta(&key).read_only);
        assert!(
            !rt.state
                .prefs
                .state
                .launcher
                .meta(&key)
                .is_some_and(|m| m.read_only)
        );
        let store = &rt.state.store;
        let saved = store.read(|c| c.get_session("saved-at-quit").is_some());
        assert!(rt.state.quitting && saved);
        writer.join().expect("the writer");
    }

    #[test]
    fn quitting_waits_for_a_session_being_removed() {
        let dir = tempfile::tempdir().expect("a directory");
        let url = sqlite_url(&dir);
        let mut rt = explained();
        saved_session(&mut rt, "doomed", ConnectionInfo::parse_url(&url).unwrap());
        let writer = quit_during(&mut rt, |s, _| {
            let key = launcher::session_key("doomed");
            crate::home::delete_session(s, "doomed".into(), key);
        });
        let left = rt.state.store.read(|c| c.get_session("doomed").is_some());
        assert!(rt.state.quitting && !left);
        writer.join().expect("the writer");
    }

    #[rstest]
    #[case::about(true)]
    #[case::another_opener(false)]
    fn nothing_replaces_the_quit_question(#[case] command: bool) {
        let mut rt = explained();
        running(&mut rt);
        rt.update(lifecycle::request_quit);
        assert!(asks(&rt.state, &ConfirmAction::Quit));
        rt.update(move |s, tx| {
            if command {
                crate::commands::run(s, crate::commands::Command::About, tx);
                assert!(s.dialog.is_none(), "commands wait");
            } else {
                // A background result opening its own dialog.
                s.dialog = Some(Dialog::About);
            }
        });
        assert!(asks(&rt.state, &ConfirmAction::Quit));
        rt.update(crate::dialogs::confirm);
        assert!(rt.state.quitting);
    }

    #[test]
    fn quit_anyway_asks_again_about_work_started_since() {
        let mut rt = explained();
        rt.update(|s, _| s.prefs.fail_with = Some("Disk full.".into()));
        rt.update(lifecycle::request_quit);
        assert!(asks(&rt.state, &ConfirmAction::QuitAnyway { running: 0 }));
        running(&mut rt);
        rt.update(crate::dialogs::confirm);
        assert!(!rt.state.quitting);
        assert!(asks(&rt.state, &ConfirmAction::Quit));
    }

    #[test]
    fn closing_other_tabs_asks_before_cancelling_a_query() {
        let mut rt = explained();
        let busy = running(&mut rt);
        let keep = draft(&mut rt, "select 1;");
        rt.update(move |s, tx| crate::tabs::close_others(s, keep, tx));
        assert!(rt.state.tab(busy).is_some());
        assert!(asks(
            &rt.state,
            &ConfirmAction::CloseTabs(vec![busy], Some(keep))
        ));
        rt.update(crate::dialogs::confirm);
        assert!(rt.state.tab(busy).is_none());
        assert_eq!(rt.state.active_tab, keep);
    }

    #[test]
    fn closing_an_inspector_cancels_its_requests_which_count_as_running() {
        let dir = tempfile::tempdir().expect("a directory");
        let mut rt = explained();
        let tab = connect(&mut rt, sqlite_url(&dir));
        run_all(
            &mut rt,
            tab,
            "CREATE VIEW slow AS WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 \
             FROM n WHERE x < 500000000) SELECT count(*) AS c FROM n;",
        );
        let conn = rt.state.conns[0].id;
        rt.update(move |s, _| {
            let view = dbcrust_gui_core::types::TableEntry {
                schema: None,
                name: "slow".into(),
                kind: dbcrust_gui_core::types::TableKind::View,
                owner: None,
            };
            crate::tabs::open_table(s, conn, view);
        });
        let inspector = rt.state.active_tab;
        rt.update(move |s, _| {
            crate::inspector::select_section(s, inspector, crate::inspector::Section::Data);
        });
        assert_eq!(rt.state.running_queries(), 1);
        rt.update(move |s, _| crate::lifecycle::request_disconnect(s, vec![conn]));
        assert!(asks(&rt.state, &ConfirmAction::Disconnect(vec![conn])));
        escape(&mut rt);
        let handle = rt.state.conns[0].handle.clone().expect("a handle");
        rt.update(move |s, tx| crate::tabs::close(s, inspector, tx));
        wait(&mut rt, "the request to stop", |_| {
            handle.pending_operations() == 0
        });
    }

    #[rstest]
    #[case::new_query("dock-new-query")]
    #[case::new_connection("dock-new-connection")]
    #[case::settings("OpenSettings")]
    fn native_menu_commands_show_the_window_first(#[case] id: &str) {
        let mut rt = explained();
        rt.request_close();
        assert!(rt.state.tray.hidden);
        let id = id.to_string();
        rt.update(move |s, tx| {
            let items = crate::menubar::items();
            let item = items.iter().find(|i| i.item_id() == id).expect("an item");
            assert!(item.invoke(s, tx));
        });
        assert!(!rt.state.tray.hidden);
    }

    #[test]
    fn about_replaces_the_standard_menu_item() {
        let items = crate::menubar::items();
        let about: Vec<_> = items
            .iter()
            .filter(|i| i.title().contains("About"))
            .collect();
        assert_eq!(about.len(), 1);
        assert!(about[0].is_about());
    }

    /// Changing the environment is only sound before other threads exist, and
    /// `main` can't run in a test: check the order it is written in.
    #[test]
    fn the_login_path_is_applied_before_anything_starts_threads() {
        let main = include_str!("main.rs");
        let at = |needle: &str| main.find(needle).unwrap_or_else(|| panic!("{needle}"));
        for starts_threads in [
            "rune::single_instance",
            "rune::prewarm_gpu",
            "ConfigStore::load",
        ] {
            assert!(at(".apply()") < at(starts_threads), "{starts_threads}");
        }
    }

    fn escape(rt: &mut Runtime<App>) {
        rt.frame(1.0 / 60.0);
        rt.key(KeyEvent {
            key: Key::Escape,
            mods: Default::default(),
        });
        rt.frame(1.0 / 60.0);
    }

    fn asks_first_close(s: &App) -> bool {
        matches!(s.question, Some(Dialog::FirstClose { .. }))
    }

    fn asks(s: &App, wanted: &ConfirmAction) -> bool {
        matches!(
            crate::dialogs::shown(s),
            Some(Dialog::Confirm(Confirm { action, .. })) if action == wanted
        )
    }

    fn settings_tabs(s: &App) -> usize {
        s.tabs
            .iter()
            .filter(|t| matches!(t.kind, TabKind::Settings))
            .count()
    }

    #[rstest]
    #[case::no_tray(None, true)]
    #[case::no_host(Some(Some(false)), true)]
    #[case::host_unknown(Some(None), true)]
    #[case::turned_off(SHOWN, false)]
    fn closing_without_a_way_back_quits(
        #[case] tray: Option<Option<bool>>,
        #[case] keep_running: bool,
    ) {
        let mut rt = window(tray);
        rt.update(move |s, _| s.prefs.change(|g| g.keep_running_in_tray = keep_running));
        // The window stays up until the process ends.
        assert_eq!(rt.request_close(), CloseResponse::Defer);
        assert!(rt.state.quitting && !rt.state.tray.hidden);
        assert!(
            crate::dialogs::shown(&rt.state).is_none(),
            "nothing to explain"
        );
        assert_eq!(rt.request_close(), CloseResponse::Close);
    }

    #[test]
    fn the_first_close_asks_and_escape_changes_nothing() {
        let mut rt = window(SHOWN);
        assert_eq!(rt.request_close(), CloseResponse::Defer);
        assert!(asks_first_close(&rt.state));
        // A second click keeps the window while the question is up.
        assert_eq!(rt.request_close(), CloseResponse::Defer);
        assert!(asks_first_close(&rt.state));
        escape(&mut rt);
        assert!(crate::dialogs::shown(&rt.state).is_none());
        assert!(!rt.state.prefs.state.tray_notice_shown);
        assert!(!rt.state.quitting && !rt.state.tray.hidden);
        assert_eq!(rt.request_close(), CloseResponse::Defer);
        assert!(asks_first_close(&rt.state), "asked again");
    }

    #[test]
    fn keep_running_hides_and_comes_back_as_it_was() {
        let mut rt = window(SHOWN);
        let first = draft(&mut rt, "select 1;");
        let second = draft(&mut rt, "select 2;");
        rt.request_close();
        rt.update(|s, _| lifecycle::keep_running_chosen(s));
        assert!(rt.state.tray.hidden && !rt.state.quitting);
        assert!(rt.state.prefs.state.tray_notice_shown);
        assert_eq!(rt.state.prefs.state.drafts.len(), 2);
        rt.frame(1.0 / 60.0);
        rt.update(|s, tx| crate::tray::perform(s, TrayCommand::Open, tx));
        assert!(!rt.state.tray.hidden);
        assert_eq!(rt.state.active_tab, second);
        assert_eq!(rt.state.query(first).unwrap().text(), "select 1;");
        assert_eq!(rt.state.query(second).unwrap().text(), "select 2;");
    }

    #[test]
    fn after_the_first_answer_closing_hides_and_reopening_shows() {
        let mut rt = explained();
        assert_eq!(rt.request_close(), CloseResponse::Close);
        assert!(rt.state.tray.hidden && !rt.state.quitting);
        assert!(crate::dialogs::shown(&rt.state).is_none());
        rt.update(|s, tx| assert!(lifecycle::reopen(s, false, tx)));
        assert!(!rt.state.tray.hidden);
    }

    #[test]
    fn quit_in_the_first_close_dialog_quits() {
        let mut rt = window(SHOWN);
        rt.request_close();
        rt.update(lifecycle::quit_chosen);
        assert!(rt.state.quitting && !rt.state.tray.hidden);
        assert!(rt.state.prefs.state.tray_notice_shown);
    }

    #[test]
    fn keep_running_needs_the_tray_to_still_be_there() {
        let mut rt = window(SHOWN);
        rt.request_close();
        rt.update(|s, _| {
            s.tray.stand_in = Some(Some(false));
            lifecycle::keep_running_chosen(s);
        });
        assert!(!rt.state.tray.hidden && !rt.state.quitting);
    }

    #[test]
    fn drafts_are_saved_on_hide_only_when_they_are_restored() {
        let mut rt = explained();
        rt.update(|s, _| s.prefs.change(|g| g.restore_drafts = false));
        draft(&mut rt, "select 'secret';");
        rt.request_close();
        assert!(rt.state.tray.hidden);
        assert!(rt.state.prefs.state.drafts.is_empty());
    }

    #[test]
    fn a_quit_without_a_running_statement_goes_through() {
        let dir = tempfile::tempdir().unwrap();
        let mut rt = window(SHOWN);
        connect(&mut rt, sqlite_url(&dir));
        assert_eq!(rt.request_quit(QuitReason::User), QuitResponse::Quit);
        assert!(rt.quitted() && rt.state.quitting);
        assert!(rt.state.conns.is_empty(), "connections are closed");
    }

    #[test]
    fn a_quit_with_a_running_statement_asks_from_every_door() {
        let mut rt = window(None);
        running(&mut rt);
        // The system's quit.
        assert_eq!(rt.request_quit(QuitReason::User), QuitResponse::Defer);
        assert!(asks(&rt.state, &ConfirmAction::Quit));
        escape(&mut rt);
        assert!(crate::dialogs::shown(&rt.state).is_none());
        // The close button, and again while the question is up.
        assert_eq!(rt.request_close(), CloseResponse::Defer);
        assert_eq!(rt.request_close(), CloseResponse::Defer);
        assert!(asks(&rt.state, &ConfirmAction::Quit));
        escape(&mut rt);
        // The app's own command.
        rt.update(lifecycle::request_quit);
        assert!(asks(&rt.state, &ConfirmAction::Quit));
        assert!(!rt.state.quitting);
        rt.update(crate::dialogs::confirm);
        assert!(rt.state.quitting);
    }

    #[test]
    fn the_tray_s_quit_shows_the_window_to_ask() {
        let mut rt = explained();
        running(&mut rt);
        rt.request_close();
        assert!(rt.state.tray.hidden, "a running statement keeps running");
        rt.update(|s, tx| crate::tray::perform(s, TrayCommand::Quit, tx));
        assert!(!rt.state.tray.hidden);
        assert!(asks(&rt.state, &ConfirmAction::Quit));
    }

    #[test]
    fn a_session_end_is_not_held_up() {
        let mut rt = window(SHOWN);
        running(&mut rt);
        assert_eq!(rt.request_quit(QuitReason::SessionEnd), QuitResponse::Quit);
        assert!(rt.quitted());
    }

    #[test]
    fn a_failed_final_save_is_said_before_quitting() {
        let mut rt = window(SHOWN);
        draft(&mut rt, "select 1;");
        rt.update(|s, _| s.prefs.fail_with = Some("Disk full.".into()));
        assert_eq!(rt.request_quit(QuitReason::User), QuitResponse::Defer);
        assert!(asks(&rt.state, &ConfirmAction::QuitAnyway { running: 0 }));
        assert!(!rt.state.quitting);
        assert!(matches!(
            &rt.state.question,
            Some(Dialog::Confirm(c)) if c.title == "Couldn’t save before quitting"
                && c.body.starts_with("Disk full.")
        ));
        escape(&mut rt);
        assert!(crate::dialogs::shown(&rt.state).is_none() && !rt.state.quitting);
        // Asked again, then given up on.
        rt.update(lifecycle::request_quit);
        rt.update(crate::dialogs::confirm);
        assert!(rt.state.quitting);
    }

    #[test]
    fn a_tray_host_that_stays_away_brings_the_window_back() {
        let mut rt = explained();
        rt.request_close();
        rt.update(|s, tx| {
            s.tray.stand_in = Some(Some(false));
            lifecycle::host_changed(s, false, tx);
        });
        rt.frame(1.0 / 60.0);
        assert!(rt.state.tray.hidden, "given a moment to come back");
        rt.update(|s, _| {
            let past = Instant::now()
                .checked_sub(HOST_GRACE)
                .expect("an uptime past the wait");
            s.tray.grace = HostGrace::default();
            s.tray.grace.host_changed(false, true, past);
        });
        rt.frame(1.0 / 60.0);
        assert!(!rt.state.tray.hidden && !rt.state.quitting);
        assert!(rt.state.notices.items().iter().any(|n| {
            n.body
                .as_deref()
                .is_some_and(|b| b.contains("window is back"))
        }));
    }

    #[test]
    fn a_host_that_returns_leaves_the_window_hidden() {
        let mut rt = explained();
        rt.request_close();
        rt.update(|s, tx| {
            lifecycle::host_changed(s, false, tx);
            lifecycle::host_changed(s, true, tx);
        });
        assert_eq!(rt.state.tray.grace, HostGrace::default());
        assert!(rt.state.tray.hidden);
    }

    #[test]
    fn turning_keep_running_off_brings_the_window_back() {
        let mut rt = explained();
        rt.request_close();
        rt.update(|s, _| crate::tray::uninstall(s));
        assert!(!rt.state.tray.hidden && !rt.state.tray.ready());
    }

    #[test]
    fn tray_picks_reach_the_app() {
        let dir = tempfile::tempdir().unwrap();
        let mut rt = explained();
        let pick = |rt: &mut Runtime<App>, command: TrayCommand| {
            rt.update(move |s, tx| crate::tray::perform(s, command, tx));
            rt.frame(1.0 / 60.0);
        };
        pick(&mut rt, TrayCommand::Settings);
        pick(&mut rt, TrayCommand::Settings);
        assert_eq!(settings_tabs(&rt.state), 1);
        // Nothing to query yet: the Connections page says so.
        pick(&mut rt, TrayCommand::NewQuery);
        assert!(matches!(
            rt.state.front().map(|t| &t.kind),
            Some(TabKind::Home)
        ));
        // Targets that are gone only bring the window up.
        rt.request_close();
        let tabs = rt.state.tabs.len();
        pick(&mut rt, TrayCommand::OpenConnection(u64::MAX));
        pick(&mut rt, TrayCommand::ConnectSession("gone".into()));
        pick(&mut rt, TrayCommand::ConnectRecent(1));
        assert!(!rt.state.tray.hidden);
        assert_eq!(rt.state.tabs.len(), tabs);

        connect(&mut rt, sqlite_url(&dir));
        let id = rt.state.conns[0].id;
        assert_eq!(
            crate::tray::snapshot(&rt.state).connections[0].label,
            "shop"
        );
        let tabs = rt.state.tabs.len();
        pick(&mut rt, TrayCommand::ConnectionNewQuery(id.as_u64()));
        assert_eq!(rt.state.tabs.len(), tabs + 1);
        pick(&mut rt, TrayCommand::Disconnect(id.as_u64()));
        assert!(rt.state.conns.is_empty());
        pick(&mut rt, TrayCommand::Quit);
        assert!(rt.state.quitting);
    }

    #[test]
    fn disconnecting_a_busy_connection_from_the_tray_shows_the_window_to_ask() {
        let dir = tempfile::tempdir().unwrap();
        let mut rt = explained();
        connect(&mut rt, sqlite_url(&dir));
        let id = rt.state.conns[0].id;
        let tab = running(&mut rt);
        rt.update(move |s, _| {
            let q = s.query_mut(tab).unwrap();
            q.conn = Some(id);
            q.running.as_mut().unwrap().conn = id;
        });
        rt.request_close();
        rt.update(|s, tx| crate::tray::perform(s, TrayCommand::DisconnectAll, tx));
        assert!(!rt.state.tray.hidden);
        assert!(asks(&rt.state, &ConfirmAction::Disconnect(vec![id])));
    }

    #[test]
    fn each_config_directory_is_its_own_instance() {
        use std::path::Path;
        let home = tempfile::tempdir().unwrap();
        let default = Some(home.path());
        let plain = crate::instance_id(home.path(), default, false);
        assert_eq!(plain, "dev.dbcrust.DBCrust");
        let slashed = format!("{}/", home.path().display());
        assert_eq!(
            crate::instance_id(Path::new(&slashed), default, false),
            plain
        );
        assert_eq!(
            crate::instance_id(home.path(), default, true),
            "dev.dbcrust.DBCrust.dev"
        );
        let dir = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let id = crate::instance_id(dir.path(), default, false);
        assert_ne!(id, plain);
        assert_ne!(crate::instance_id(other.path(), default, false), id);
        // A D-Bus name: no element starts with a digit.
        assert!(
            id.split('.')
                .all(|part| part.starts_with(|c: char| c.is_ascii_alphabetic())
                    && part.chars().all(|c| c.is_ascii_alphanumeric())),
            "{id}"
        );
    }
}

/// A runtime on the Saved queries page with `alpha` (global) and `beta`
/// (PostgreSQL), `alpha` in the editor.
fn saved_queries_page() -> Runtime<App> {
    let mut rt = runtime();
    rt.update(|s, _| {
        for (name, sql, engine) in [
            ("alpha", "SELECT $1", None),
            ("beta", "SELECT 2", Some(DatabaseType::PostgreSQL)),
        ] {
            s.store
                .save_named_query(name, sql, engine)
                .expect("save the query");
        }
        crate::tabs::open_settings(s, Some(crate::settings::Page::SavedQueries));
        saved_queries::select(s, "global::alpha".into());
    });
    rt
}

fn editor_name(s: &App) -> Option<&str> {
    s.settings
        .saved
        .editing
        .as_ref()
        .map(|d| d.name.text.as_str())
}

fn edit_name(rt: &mut Runtime<App>, name: &str) {
    let name = name.to_string();
    rt.update(move |s, _| {
        s.settings
            .saved
            .editing
            .as_mut()
            .expect("an editor")
            .name
            .replace_text(name);
    });
}

#[test]
fn switching_with_unsaved_edits_asks_and_delete_confirms() {
    let mut rt = saved_queries_page();
    let beta = "postgresql::beta".to_string();
    edit_name(&mut rt, "unsaved");
    for leaving in [Pending::Select(beta.clone()), Pending::New, Pending::Close] {
        rt.update(move |s, _| saved_queries::leave(s, leaving));
        assert!(rt.state.settings.saved.pending.is_some(), "it asks first");
        assert_eq!(editor_name(&rt.state), Some("unsaved"));
        rt.update(|s, _| s.settings.saved.pending = None);
    }
    // Confirming discards them
    let k = beta.clone();
    rt.update(move |s, _| {
        saved_queries::select(s, k);
        saved_queries::discard(s);
    });
    assert_eq!(editor_name(&rt.state), Some("beta"));
    // Delete removes it and the neighbour takes the selection
    let k = beta.clone();
    rt.update(move |s, _| saved_queries::delete(s, k));
    wait(&mut rt, "the delete", |s| !s.settings.saved.saving);
    assert!(rt.state.store.saved_query(&beta).is_none());
    assert_eq!(editor_name(&rt.state), Some("alpha"));
}

#[test]
fn saving_in_the_manager_and_duplicating_a_query() {
    let mut rt = saved_queries_page();
    rt.update(|s, _| saved_queries::duplicate(s));
    assert_eq!(editor_name(&rt.state), Some("alpha copy"));
    // ⌘S, as in a query tab
    rt.update(|s, tx| crate::commands::run(s, crate::commands::Command::SaveQuery, tx));
    wait(&mut rt, "the save", |s| !s.settings.saved.saving);
    let copy = rt.state.store.saved_query("global::alpha copy");
    assert_eq!(copy.map(|q| q.query), Some("SELECT $1".into()));
    let draft = rt.state.settings.saved.editing.as_ref().unwrap();
    assert!(!draft.dirty(), "what was saved is not an unsaved edit");
}

#[test]
fn opening_an_edited_query_uses_the_edits_and_a_matching_connection() {
    let mut rt = saved_queries_page();
    let dir = tempfile::tempdir().unwrap();
    connect(&mut rt, sqlite_url(&dir));
    rt.update(|s, _| {
        // A PostgreSQL query has nowhere to run on SQLite
        saved_queries::select(s, "postgresql::beta".into());
        let draft = s.settings.saved.editing.as_mut().unwrap();
        draft.sql.replace_text("SELECT 3".to_string());
        saved_queries::open_in_tab(s, "postgresql::beta");
    });
    let q = rt.state.query(rt.state.active_tab).unwrap();
    assert_eq!(q.text(), "SELECT 3");
    assert!(q.conn.is_none(), "not bound to a SQLite connection");
    assert!(q.is_modified(), "the stored query is still SELECT 2");
}

#[test]
fn saving_a_selection_keeps_the_tab_unbound() {
    let dir = tempfile::tempdir().unwrap();
    let mut rt = runtime();
    let tab = connect(&mut rt, sqlite_url(&dir));
    rt.update(move |s, _| {
        let q = s.query_mut(tab).unwrap();
        q.set_text("select 1; select 2;");
        q.editor.focus = 0;
        q.editor.anchor = "select 1;".len();
        crate::files::save_named(s, tab, "first".into(), NamedQueryScope::Global).unwrap();
    });
    wait(&mut rt, "the saved query", |s| {
        s.store.saved_query("global::first").is_some()
    });
    let saved = rt.state.store.saved_query("global::first").unwrap();
    assert_eq!(saved.query, "select 1;");
    assert!(rt.state.query(tab).unwrap().target.is_none());
}

#[test]
fn toggle_read_only_changes_the_connection_the_front_tab_shows() {
    let (first, second) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut rt = runtime();
    let tab = connect(&mut rt, sqlite_url(&first));
    let shown = rt.state.conns[0].id;
    let url = sqlite_url(&second);
    rt.update(move |s, _| crate::conns::connect(s, ConnectRequest::url(url), "other".into()));
    wait(&mut rt, "the second connection", |s| s.conns.len() == 2);
    let other = rt.state.conns[1].id;
    rt.update(move |s, tx| {
        crate::tabs::activate(s, tab);
        // The sidebar points elsewhere than the visible query tab
        s.active_conn = Some(other);
        crate::commands::run(s, crate::commands::Command::ToggleReadOnly, tx);
    });
    assert!(rt.state.conn(shown).unwrap().summary.read_only);
    assert!(!rt.state.conn(other).unwrap().summary.read_only);
}

#[test]
fn a_session_is_never_written_before_its_read_only_label() {
    let _file = state_file();
    let dir = tempfile::tempdir().unwrap();
    let mut rt = runtime();
    connect(&mut rt, sqlite_url(&dir));
    let id = rt.state.conns[0].id;
    rt.update(move |s, _| {
        crate::conns::set_read_only(s, id, true);
        crate::conns::save_session(s, id, "read-only-shop".into());
    });
    // Poll the store, not the app: no callback of the app has run yet when
    // the session appears
    let store = rt.state.store.clone();
    wait(&mut rt, "the session", move |_| {
        store.read(|c| c.get_session("read-only-shop").is_some())
    });
    let key = launcher::session_key("read-only-shop");
    let saved = dbcrust_gui_core::gui_state::GuiState::load();
    assert!(saved.launcher.meta(&key).is_some_and(|m| m.read_only));
}

#[test]
fn settings_opened_while_the_store_is_busy_load_once_it_is_free() {
    let mut rt = runtime();
    let store = rt.state.store.clone();
    let (locked, is_locked) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let writer = std::thread::spawn(move || {
        store.update(|_| {
            locked.send(()).unwrap();
            let _ = released.recv_timeout(Duration::from_secs(10));
        });
    });
    is_locked.recv().unwrap();
    rt.update(|s, _| crate::tabs::open_settings(s, None));
    assert!(rt.state.settings.config.is_none(), "the store is busy");
    release.send(()).unwrap();
    writer.join().unwrap();
    wait(&mut rt, "the settings", |s| s.settings.config.is_some());
}

/// A live Docker connection to `pg` on the daemon `pin`, without a backend.
fn docker_connection(rt: &mut Runtime<App>, pin: &str) -> dbcrust_gui_core::ConnectionId {
    let id = dbcrust_gui_core::ConnectionId::next();
    let identity = launcher::TargetIdentity::container("pg", Some(pin));
    rt.update(move |s, _| {
        let summary = dbcrust_gui_core::types::ConnectionSummary {
            id,
            db_type: DatabaseType::PostgreSQL,
            database: String::new(),
            host: "pg".into(),
            port: 5432,
            user: String::new(),
            display_url: "docker://pg".into(),
            label: "pg".into(),
            session_name: None,
            read_only: false,
            query_scope: None,
        };
        crate::conns::register(s, None, summary, Some(identity), None);
    });
    id
}

#[test]
fn a_draft_does_not_bind_to_a_container_of_the_same_name_on_another_daemon() {
    let mut rt = runtime();
    let production = docker_connection(&mut rt, "unix:///production.sock");
    let tab = rt.state.active_tab;
    rt.update(move |s, _| {
        s.query_mut(tab).unwrap().set_text("delete from t");
        crate::conns::disconnect(s, production);
    });
    docker_connection(&mut rt, "unix:///local.sock");
    assert!(
        rt.state.query(tab).unwrap().conn.is_none(),
        "another daemon"
    );

    // A draft saved without the digest does not guess among daemons
    rt.update(move |s, _| s.query_mut(tab).unwrap().conn_print = None);
    let again = docker_connection(&mut rt, "unix:///production.sock");
    assert!(rt.state.query(tab).unwrap().conn.is_none(), "ambiguous");
    rt.update(move |s, _| crate::conns::disconnect(s, again));
}

#[test]
fn a_draft_binds_again_to_the_same_container_on_the_same_daemon() {
    let mut rt = runtime();
    let first = docker_connection(&mut rt, "unix:///a.sock");
    let tab = rt.state.active_tab;
    rt.update(move |s, _| {
        s.query_mut(tab).unwrap().set_text("select 1");
        crate::conns::disconnect(s, first);
    });
    let again = docker_connection(&mut rt, "unix:///a.sock");
    assert_eq!(rt.state.query(tab).unwrap().conn, Some(again));
}

fn restore(rt: &mut Runtime<App>, drafts: Vec<Draft>) -> Vec<TabId> {
    let before = rt.state.tabs.len();
    rt.update(move |s, _| {
        s.prefs.state.restore_drafts = true;
        s.prefs.state.drafts = drafts;
        crate::tabs::restore_drafts(s);
    });
    rt.state.tabs[before..].iter().map(|t| t.id).collect()
}

fn draft(sql: &str, target: DraftTarget) -> Draft {
    Draft {
        title: "Restored".into(),
        sql: sql.into(),
        target: Some(target),
        ..Default::default()
    }
}

#[test]
fn a_restored_saved_query_is_resolved_by_the_store() {
    let mut rt = runtime();
    rt.update(|s, _| {
        s.store
            .save_named_query("daily", "select 1", None)
            .expect("save the query");
    });
    let by_name = |name: &str| DraftTarget::SavedQuery {
        name: name.into(),
        engine: None,
    };
    let tabs = restore(
        &mut rt,
        vec![
            draft("select 2", by_name("daily")),
            draft("select 3", by_name("gone")),
            draft(
                "select 1",
                DraftTarget::SavedQueryKey {
                    key: "global::daily".into(),
                },
            ),
        ],
    );
    let edited = rt.state.query(tabs[0]).unwrap();
    assert!(matches!(
        &edited.target,
        Some(SaveTarget::Saved { key, name }) if key == "global::daily" && name == "daily"
    ));
    assert_eq!(edited.text(), "select 2", "the draft's text is kept");
    assert!(edited.is_modified());
    assert!(rt.state.query(tabs[1]).unwrap().target.is_none(), "gone");
    let same = rt.state.query(tabs[2]).unwrap();
    assert!(matches!(&same.target, Some(SaveTarget::Saved { name, .. }) if name == "daily"));
    assert!(!same.is_modified());
}

#[test]
fn a_restored_file_binds_only_once_it_is_read() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("report.sql");
    std::fs::write(&file, "select 1").unwrap();
    let huge = dir.path().join("dump.sql");
    std::fs::File::create(&huge)
        .unwrap()
        .set_len(9 * 1024 * 1024)
        .unwrap();
    let mut rt = runtime();
    let target = |path: &std::path::Path| DraftTarget::File { path: path.into() };
    let tabs = restore(
        &mut rt,
        vec![
            draft("select 2", target(&file)),
            draft("select 3", target(&dir.path().join("missing.sql"))),
            draft("select 4", target(&huge)),
        ],
    );
    let q = rt.state.query(tabs[0]).unwrap();
    assert_eq!(q.text(), "select 2", "the text is there at once");
    assert!(q.target.is_none(), "the file is not read on the UI thread");
    assert!(q.draft_target().is_some(), "and the draft keeps its file");
    let ids = tabs.clone();
    wait(&mut rt, "the files", move |s| {
        ids.iter()
            .all(|id| s.query(*id).is_some_and(|q| q.pending_file.is_none()))
    });
    let q = rt.state.query(tabs[0]).unwrap();
    assert!(matches!(&q.target, Some(SaveTarget::File(path)) if *path == file));
    assert!(q.is_modified());
    assert!(rt.state.query(tabs[1]).unwrap().target.is_none());
    assert!(rt.state.query(tabs[2]).unwrap().target.is_none());
}

#[test]
fn an_opened_file_lands_where_the_open_started() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("report.sql");
    std::fs::write(&file, "select 1").unwrap();
    let mut rt = runtime();
    let tab = connect(&mut rt, sqlite_url(&dir));
    let conn = rt.state.conns[0].id;
    let path = file.clone();
    rt.update(move |s, _| {
        let to = crate::files::destination(s);
        // The user moves on while the file is chosen and read
        crate::tabs::show_home(s);
        crate::files::load(s, path, to);
    });
    wait(&mut rt, "the file", move |s| {
        s.query(tab).is_some_and(|q| q.target.is_some())
    });
    let q = rt.state.query(tab).unwrap();
    assert_eq!((q.text(), q.conn), ("select 1", Some(conn)));
}

#[test]
fn saving_and_deleting_queries_do_not_wait_for_a_busy_store() {
    let mut rt = saved_queries_page();
    edit_name(&mut rt, "gamma");
    while_the_store_is_busy(&mut rt, "⌘S", saved_queries::save);
    assert!(rt.state.store.saved_query("global::gamma").is_some());

    while_the_store_is_busy(&mut rt, "delete", |s| {
        saved_queries::delete(s, "global::gamma".into())
    });
    assert!(rt.state.store.saved_query("global::gamma").is_none());
}

/// Run `action` while another writer holds the store: it must return at once
/// and finish when the store is free.
fn while_the_store_is_busy(rt: &mut Runtime<App>, what: &str, action: impl FnOnce(&mut App)) {
    let store = rt.state.store.clone();
    let (locked, is_locked) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let writer = std::thread::spawn(move || {
        store.update(|_| {
            locked.send(()).unwrap();
            let _ = released.recv_timeout(Duration::from_secs(10));
        });
    });
    is_locked.recv().unwrap();
    let started = Instant::now();
    rt.update(|s, _| action(s));
    assert!(started.elapsed() < Duration::from_secs(5), "{what} waited");
    assert!(rt.state.settings.saved.saving, "{what} is not pending");
    release.send(()).unwrap();
    writer.join().unwrap();
    wait(rt, what, |s| !s.settings.saved.saving);
}

#[test]
fn a_session_that_could_not_be_replaced_keeps_its_read_only_label() {
    let _file = state_file();
    let dir = tempfile::tempdir().unwrap();
    let url = sqlite_url(&dir);
    let mut rt = runtime();
    connect(&mut rt, url.clone());
    saved_session(&mut rt, "guarded", ConnectionInfo::parse_url(&url).unwrap());
    let key = launcher::session_key("guarded");
    mark_read_only(&mut rt, key.clone());
    let id = rt.state.conns[0].id;
    let labelled = key.clone();
    rt.update(move |s, _| {
        // The connection is gone under the save
        s.conns[0].handle.as_ref().expect("a handle").close();
        crate::conns::save_session(s, id, "guarded".into());
        assert!(s.home.meta(&labelled).read_only, "only tightened so far");
    });
    wait(&mut rt, "the failure", |s| {
        s.notices
            .items()
            .iter()
            .any(|n| n.title == "Couldn't save the session")
    });
    assert!(rt.state.home.meta(&key).read_only);
}

#[test]
fn an_older_state_snapshot_does_not_erase_a_session_label() {
    let _file = state_file();
    let dir = tempfile::tempdir().unwrap();
    let mut rt = runtime();
    connect(&mut rt, sqlite_url(&dir));
    let id = rt.state.conns[0].id;
    // A change whose write is still to run
    rt.update(|s, _| s.prefs.change(|g| g.tray_notice_shown = true));
    let older = rt.state.prefs.write();
    rt.update(move |s, _| {
        crate::conns::set_read_only(s, id, true);
        crate::conns::save_session(s, id, "ordered".into());
    });
    wait(&mut rt, "the session", |s| {
        s.home.sessions.iter().any(|x| x.name == "ordered")
    });
    older().unwrap();
    let saved = dbcrust_gui_core::gui_state::GuiState::load();
    let meta = saved.launcher.meta(&launcher::session_key("ordered"));
    assert!(meta.is_some_and(|m| m.read_only), "{meta:?}");
}

/// A live connection Vault at `server` issued the login of, without a
/// backend.
fn vault_connection(rt: &mut Runtime<App>, server: Option<&str>) -> dbcrust_gui_core::ConnectionId {
    let id = dbcrust_gui_core::ConnectionId::next();
    let url = "vault://ro@database/app";
    let identity = launcher::TargetIdentity::from_url(url)
        .expect("a Vault URL")
        .with_actual_vault_server(server);
    rt.update(move |s, _| {
        let summary = dbcrust_gui_core::types::ConnectionSummary {
            id,
            db_type: DatabaseType::PostgreSQL,
            database: "app".into(),
            host: "db".into(),
            port: 5432,
            user: "v-ro".into(),
            display_url: url.into(),
            label: "app".into(),
            session_name: None,
            read_only: false,
            query_scope: None,
        };
        crate::conns::register(s, None, summary, Some(identity), None);
    });
    id
}

#[test]
fn one_vault_path_on_two_servers_is_two_targets() {
    let mut rt = runtime();
    let production = vault_connection(&mut rt, Some("https://vault-a"));
    let tab = rt.state.active_tab;
    let target = launcher::TargetIdentity::from_url("vault://ro@database/app").unwrap();
    let find = |rt: &Runtime<App>, server: Option<&str>| {
        let target = target.clone().with_vault_server(server);
        crate::conns::find_open(&rt.state, &target, false)
    };
    assert_eq!(find(&rt, Some("https://vault-a/")), Some(production));
    assert_eq!(find(&rt, Some("https://vault-b")), None);
    assert_eq!(find(&rt, None), None, "which server is not known");

    rt.update(move |s, _| {
        s.query_mut(tab).unwrap().set_text("delete from t");
        crate::conns::disconnect(s, production);
    });
    vault_connection(&mut rt, Some("https://vault-b"));
    assert!(
        rt.state.query(tab).unwrap().conn.is_none(),
        "another server"
    );
    let again = vault_connection(&mut rt, Some("https://vault-a"));
    assert_eq!(rt.state.query(tab).unwrap().conn, Some(again));

    // Not even one unknown server stands for another
    let unknown = vault_connection(&mut rt, None);
    assert_eq!(find(&rt, None), None, "{unknown}");
}

#[test]
fn opening_a_query_follows_the_engine_chosen_in_the_editor() {
    let mut rt = saved_queries_page();
    let dir = tempfile::tempdir().unwrap();
    connect(&mut rt, sqlite_url(&dir));
    let conn = rt.state.conns[0].id;
    rt.update(|s, _| {
        saved_queries::select(s, "postgresql::beta".into());
        let draft = s.settings.saved.editing.as_mut().unwrap();
        draft.scope = NamedQueryScope::Global;
        saved_queries::open_in_tab(s, "postgresql::beta");
    });
    let q = rt.state.query(rt.state.active_tab).unwrap();
    assert_eq!(q.conn, Some(conn));
}

#[test]
fn editing_a_recent_srv_connection_shows_that_it_encrypts() {
    let url = "mongodb+srv://app@cluster.example.net/shop";
    let mut rt = runtime();
    rt.update(move |s, _| {
        s.store
            .update_recents(|config| {
                config.add_recent_connection(
                    url.into(),
                    "atlas".into(),
                    DatabaseType::MongoDB,
                    true,
                )
            })
            .expect("remember the recent");
        crate::home::reload_from_store(s);
        crate::home::form::edit_entry(s, &launcher::recent_key(url), false);
    });
    let options = &rt.state.home.form.options;
    assert!(
        options.contains(&("tls".into(), "true".into())),
        "{options:?}"
    );
}
