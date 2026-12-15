//! Saved queries in the app: a call (`name arg "arg 2"`) typed in the editor
//! runs the saved SQL filled in, through the normal path, against a real
//! SQLite file (no GPU, no display).

use crate::app::App;
use crate::query::{Outcome, Output};
use crate::tests::{connect, run_all, runtime, sqlite_url, wait};
use dbcrust_gui_core::dbcrust_app::config::NamedQueryScope;
use dbcrust_gui_core::{GuiError, TabId};
use rune::Runtime;

fn save(rt: &mut Runtime<App>, name: &str, sql: &str) {
    save_in(rt, name, sql, NamedQueryScope::Global);
}

fn save_in(rt: &mut Runtime<App>, name: &str, sql: &str, scope: NamedQueryScope) {
    rt.state
        .store
        .update_named_query(None, name, sql, scope, None)
        .expect("a saved query");
    rt.frame(1.0 / 60.0);
}

/// Put `text` in the tab (caret at its end) and run the statement there.
fn run_call(rt: &mut Runtime<App>, tab: TabId, text: &str) {
    let text = text.to_string();
    rt.update(move |s, tx| {
        s.query_mut(tab).unwrap().set_text(text);
        crate::query::run::run_current(s, tab, tx);
    });
    rt.frame(1.0 / 60.0);
    wait(rt, "the run", move |s| {
        s.query(tab).is_some_and(|q| !q.is_running())
    });
}

/// The error the last run ended with: above the earlier results when there
/// are some, on the page otherwise.
fn failure(rt: &Runtime<App>, tab: TabId) -> GuiError {
    let q = rt.state.query(tab).unwrap();
    if let Some(f) = &q.failed {
        return f.error.clone();
    }
    match &q.output {
        Output::Failed(f) => f.error.clone(),
        Output::Results {
            failure: Some(f), ..
        } => f.error.clone(),
        other => panic!("a failure expected, got {other:?}"),
    }
}

fn rows(rt: &Runtime<App>, tab: TabId) -> Vec<Vec<Option<String>>> {
    match &rt.state.query(tab).unwrap().output {
        Output::Results {
            outcomes, shown, ..
        } => match &outcomes[*shown] {
            Outcome::Rows(rs) => rs.rows.clone(),
            other => panic!("rows expected, got {other:?}"),
        },
        other => panic!("results expected, got {other:?}"),
    }
}

const MIGRATIONS: &str = "create table django_migrations (app text, name text, applied text);\n\
    insert into django_migrations values ('accounts_core', '0001_initial', '2026-03-18');";

const IS_APPLIED: &str =
    "select applied from django_migrations where app = '$1' and name like '$2%'";

fn connected() -> (Runtime<App>, TabId, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let mut rt = runtime();
    let tab = connect(&mut rt, sqlite_url(&dir));
    (rt, tab, dir)
}

#[test]
fn a_call_with_quoted_arguments_runs_the_saved_sql_filled_in() {
    let (mut rt, tab, _dir) = connected();
    run_all(&mut rt, tab, MIGRATIONS);
    save(&mut rt, "is_django_migration_applied", IS_APPLIED);
    let before = rt.state.history.len();
    run_call(
        &mut rt,
        tab,
        r#"is_django_migration_applied "accounts_core" "0001""#,
    );
    assert_eq!(rows(&rt, tab), vec![vec![Some("2026-03-18".to_string())]]);
    assert_eq!(rt.state.history.len(), before + 1);
    let last = &rt.state.history.recent(1)[0];
    assert_eq!(
        last.sql,
        "select applied from django_migrations where app = 'accounts_core' and name like '0001%'",
        "the history keeps the SQL that ran, not the call"
    );
}

#[test]
fn a_wrong_number_of_arguments_sends_nothing_and_says_what_is_needed() {
    let (mut rt, tab, _dir) = connected();
    run_all(&mut rt, tab, MIGRATIONS);
    save(&mut rt, "is_django_migration_applied", IS_APPLIED);
    let before = rt.state.history.len();
    run_call(
        &mut rt,
        tab,
        r#"is_django_migration_applied "accounts_core""#,
    );
    let GuiError::SavedQuery(message) = failure(&rt, tab) else {
        panic!("a saved query error expected")
    };
    assert!(
        message.starts_with("is_django_migration_applied needs 2 arguments, got 1."),
        "{message}"
    );
    assert!(
        message.contains("Usage: is_django_migration_applied <$1> <$2>"),
        "{message}"
    );
    assert!(
        message.ends_with(IS_APPLIED),
        "the saved SQL follows: {message}"
    );
    assert_eq!(rt.state.history.len(), before, "nothing was executed");
    rt.frame(1.0 / 60.0);
    assert!(rt.find("failure-banner").is_some(), "the failure shows");
}

#[test]
fn the_read_only_guard_judges_what_a_call_expands_to() {
    let (mut rt, tab, _dir) = connected();
    run_all(
        &mut rt,
        tab,
        "create table people (id integer primary key);\ninsert into people values (1);",
    );
    let conn = rt.state.conns[0].id;
    rt.update(move |s, _| crate::conns::set_read_only(s, conn, true));
    for _ in 0..20 {
        std::thread::sleep(std::time::Duration::from_millis(10));
        rt.frame(1.0 / 60.0);
    }
    save(&mut rt, "tidy", "delete from people where id = $1");
    save(&mut rt, "delete_report", "select count(*) from people");
    run_call(&mut rt, tab, "tidy 1");
    assert!(
        matches!(failure(&rt, tab), GuiError::ReadOnly(_)),
        "{:?}",
        failure(&rt, tab)
    );
    run_call(&mut rt, tab, "delete_report");
    assert_eq!(
        rows(&rt, tab),
        vec![vec![Some("1".to_string())]],
        "the row is still there, and a name that looks like a write is not one"
    );
}

#[test]
fn run_all_refuses_the_whole_batch_when_one_call_cannot_run() {
    let (mut rt, tab, _dir) = connected();
    run_all(&mut rt, tab, "create table t (x integer);");
    save(&mut rt, "tidy", "delete from t where x = $1");
    let before = rt.state.history.len();
    run_all(&mut rt, tab, "select 1;\ntidy;\nselect 2;");
    assert!(matches!(failure(&rt, tab), GuiError::SavedQuery(_)));
    assert_eq!(rt.state.history.len(), before, "not even the first ran");
}

#[test]
fn a_call_between_blank_lines_is_a_statement_of_its_own() {
    let (mut rt, tab, _dir) = connected();
    run_all(&mut rt, tab, "create table people (id integer);");
    save(&mut rt, "count_people", "select count(*) from people");
    run_all(&mut rt, tab, "select 1\n\ncount_people\n\nselect 2");
    let q = rt.state.query(tab).unwrap();
    let Output::Results { outcomes, .. } = &q.output else {
        panic!("results expected, got {:?}", q.output)
    };
    assert_eq!(outcomes.len(), 3);

    // With the caret on the call, Run says what it will run and runs only it.
    rt.update(move |s, tx| {
        let q = s.query_mut(tab).unwrap();
        q.editor.set_caret("select 1\n\ncount".len());
        let target = crate::query::run::target(s, s.query(tab).unwrap());
        assert!(
            target
                .detail
                .as_deref()
                .is_some_and(|d| d.contains("saved query")),
            "{:?}",
            target.detail
        );
        crate::query::run::run_current(s, tab, tx);
    });
    wait(&mut rt, "the run", move |s| {
        s.query(tab).is_some_and(|q| !q.is_running())
    });
    assert_eq!(rows(&rt, tab), vec![vec![Some("0".to_string())]]);
    let Output::Results { outcomes, .. } = &rt.state.query(tab).unwrap().output else {
        panic!("results expected")
    };
    assert_eq!(outcomes.len(), 1);
}

#[test]
fn a_call_glued_to_other_text_is_refused_with_how_to_fix_it() {
    let (mut rt, tab, _dir) = connected();
    run_all(&mut rt, tab, "create table people (id integer);");
    save(&mut rt, "count_people", "select count(*) from people");
    let before = rt.state.history.len();
    run_all(&mut rt, tab, "count_people\nselect 2");
    let GuiError::SavedQuery(message) = failure(&rt, tab) else {
        panic!("a saved query error expected")
    };
    assert_eq!(
        message,
        "count_people is a saved query: its call must be a statement of its own. Put ; between it and the rest. If count_people was meant as a column or an alias in this SQL, only remove the blank line before it."
    );
    assert_eq!(rt.state.history.len(), before);
}

#[test]
fn a_saved_query_of_two_statements_runs_both_and_cannot_be_explained() {
    let (mut rt, tab, _dir) = connected();
    save(&mut rt, "pair", "select 1; select 2");
    save(&mut rt, "one", "select 1 as one");
    run_call(&mut rt, tab, "pair");
    let Output::Results { outcomes, .. } = &rt.state.query(tab).unwrap().output else {
        panic!("results expected")
    };
    assert_eq!(outcomes.len(), 2);

    let before = rt.state.history.len();
    rt.update(move |s, tx| {
        s.query_mut(tab).unwrap().set_text("pair");
        crate::query::run::explain(s, tab, false, tx);
    });
    assert!(!rt.state.query(tab).unwrap().is_running());
    assert!(
        rt.state
            .notices
            .items()
            .iter()
            .any(|n| n.title == "Can't explain several statements")
    );
    assert_eq!(rt.state.history.len(), before);

    rt.update(move |s, tx| {
        s.query_mut(tab).unwrap().set_text("one");
        crate::query::run::explain(s, tab, false, tx);
    });
    wait(&mut rt, "the plan", move |s| {
        s.query(tab).is_some_and(|q| !q.is_running())
    });
    assert!(matches!(
        rt.state.query(tab).unwrap().output,
        Output::Plan(_)
    ));
}

#[test]
fn a_connection_calls_its_session_then_engine_then_global_queries() {
    let (mut rt, tab, _dir) = connected();
    let scope = rt.state.conns[0].summary.query_scope.clone();
    let scope = scope.expect("a connection knows its session identifier");
    save(&mut rt, "who", "select 'global' as w");
    save_in(
        &mut rt,
        "who",
        "select 'sqlite' as w",
        NamedQueryScope::DatabaseType(dbcrust_gui_core::DatabaseType::SQLite),
    );
    save_in(
        &mut rt,
        "mine",
        "select 'mine' as w",
        NamedQueryScope::Session(scope),
    );
    save_in(
        &mut rt,
        "theirs",
        "select 'theirs' as w",
        NamedQueryScope::Session("somewhere/else".into()),
    );
    let callable = crate::query::callable(&rt.state, rt.state.query(tab).unwrap());
    let names: Vec<&str> = callable.iter().map(|q| q.name.as_str()).collect();
    assert_eq!(names, ["mine", "who"], "{names:?}");
    run_call(&mut rt, tab, "who");
    assert_eq!(rows(&rt, tab), vec![vec![Some("sqlite".to_string())]]);
    run_call(&mut rt, tab, "mine");
    assert_eq!(rows(&rt, tab), vec![vec![Some("mine".to_string())]]);
}

#[test]
fn completion_offers_a_saved_query_and_stays_quiet_in_its_arguments() {
    let (mut rt, tab, _dir) = connected();
    save(&mut rt, "is_django_migration_applied", IS_APPLIED);
    rt.update(move |s, _| {
        let q = s.query_mut(tab).unwrap();
        q.set_text("is_dj");
        crate::query::completion::open(s, tab);
    });
    let q = rt.state.query(tab).unwrap();
    assert!(
        q.completion
            .items
            .iter()
            .any(|c| c.kind == dbcrust_gui_core::completion::CandidateKind::SavedQuery),
        "{:?}",
        q.completion.items
    );
    rt.update(move |s, _| crate::query::completion::accept(s, tab, None));
    let q = rt.state.query(tab).unwrap();
    assert_eq!(q.text(), "is_django_migration_applied ");
    assert_eq!(q.editor.focus, q.text().len());
    assert!(!q.completion.open);
    // Typing an argument opens nothing: no AND, no keywords.
    rt.update(move |s, _| {
        let q = s.query_mut(tab).unwrap();
        q.editor.insert("acc");
        crate::query::completion::open(s, tab);
    });
    assert!(!rt.state.query(tab).unwrap().completion.open);
}

#[test]
fn using_a_saved_query_puts_it_in_the_editor_and_never_binds_the_tab() {
    let (mut rt, tab, _dir) = connected();
    save(&mut rt, "is_django_migration_applied", IS_APPLIED);
    save(&mut rt, "count_people", "select count(*) from people");
    let key = |rt: &Runtime<App>, name: &str| {
        rt.state
            .store
            .all_named_queries()
            .iter()
            .find(|q| q.name == name)
            .map(|q| q.key.clone())
            .unwrap()
    };
    let title = rt.state.query(tab).unwrap().title.clone();
    let with_params = key(&rt, "is_django_migration_applied");
    let without = key(&rt, "count_people");

    rt.update(move |s, _| {
        s.query_mut(tab).unwrap().set_text("");
        crate::files::use_saved_query(s, tab, &with_params);
    });
    let q = rt.state.query(tab).unwrap();
    assert_eq!(q.text(), "is_django_migration_applied ");
    assert_eq!(q.editor.focus, q.text().len());
    assert!(q.target.is_none(), "a tab is bound only by editing");
    assert_eq!(q.title, title);

    rt.update(move |s, _| {
        s.query_mut(tab).unwrap().set_text("");
        crate::files::use_saved_query(s, tab, &without);
    });
    assert_eq!(
        rt.state.query(tab).unwrap().text(),
        "select count(*) from people"
    );
    assert!(rt.state.query(tab).unwrap().target.is_none());

    // On text already there: a paragraph of its own, which runs alone.
    run_all(&mut rt, tab, "create table people (id integer);");
    let with_params = key(&rt, "count_people");
    rt.update(move |s, _| {
        let q = s.query_mut(tab).unwrap();
        q.set_text("select 1");
        crate::files::use_saved_query(s, tab, &with_params);
    });
    assert_eq!(
        rt.state.query(tab).unwrap().text(),
        "select 1\n\nselect count(*) from people"
    );
}

#[test]
fn the_palette_uses_a_saved_query_and_edits_it_on_request() {
    let (mut rt, tab, _dir) = connected();
    save(&mut rt, "is_django_migration_applied", IS_APPLIED);
    rt.update(move |s, _| s.query_mut(tab).unwrap().set_text(""));
    rt.update(|s, tx| crate::palette::run_label(s, "is_django_migration_applied", tx));
    assert_eq!(
        rt.state.query(tab).unwrap().text(),
        "is_django_migration_applied "
    );

    let tabs = rt.state.tabs.len();
    rt.update(|s, tx| {
        crate::palette::run_label(s, "Edit saved query “is_django_migration_applied”", tx)
    });
    assert_eq!(rt.state.tabs.len(), tabs + 1);
    let edited = rt.state.query(rt.state.active_tab).unwrap();
    assert_eq!(edited.text(), IS_APPLIED);
    assert!(matches!(
        &edited.target,
        Some(crate::query::SaveTarget::Saved { name, .. }) if name == "is_django_migration_applied"
    ));
    rt.frame(1.0 / 60.0);
    assert!(
        rt.find("editing-chip").is_some(),
        "the toolbar says the tab edits a saved query"
    );
}

#[test]
fn format_leaves_a_call_as_written() {
    let (mut rt, tab, _dir) = connected();
    save(&mut rt, "count_people", "select count(*) from people");
    rt.update(move |s, _| {
        s.query_mut(tab)
            .unwrap()
            .set_text("select  1\n\ncount_people\n\nselect  2");
        crate::query::format_sql(s, tab);
    });
    assert_eq!(
        rt.state.query(tab).unwrap().text(),
        "SELECT 1\n\ncount_people\n\nSELECT 2"
    );
}

#[test]
fn every_saved_scene_shows_its_card() {
    for name in ["saved-call", "saved-complete"] {
        let (_, scene) = crate::scenes::SCENES
            .iter()
            .find(|(n, _)| *n == name)
            .unwrap();
        let mut state = App::demo();
        scene(&mut state);
        let mut rt = Runtime::new(
            state,
            crate::shell::view,
            (1280.0, 800.0),
            rune::Env {
                system_dark: false,
                scale: 1.0,
            },
        );
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);
        let card = if name == "saved-call" {
            "saved-hint"
        } else {
            "saved-card-beside"
        };
        assert!(rt.find(card).is_some(), "{name} draws {card}");
    }
}
