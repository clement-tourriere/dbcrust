//! Saved queries, second round: what the review of the first one found. Each
//! test states the behaviour in literal text and numbers (never against the
//! list or constant that implements it); the ones that run SQL use a real
//! SQLite file.

use crate::app::App;
use crate::query::{Output, completion};
use crate::test_util::{rect_of, scene_runtime};
use crate::tests::{connect, run_all, runtime, sqlite_url, wait};
use dbcrust_gui_core::dbcrust_app::config::NamedQueryScope;
use dbcrust_gui_core::{ConnectRequest, GuiError, TabId};
use rune::Runtime;

fn save(rt: &mut Runtime<App>, name: &str, sql: &str) -> String {
    rt.state
        .store
        .update_named_query(None, name, sql, NamedQueryScope::Global, None)
        .expect("a saved query");
    rt.frame(1.0 / 60.0);
    key_of(rt, name)
}

fn key_of(rt: &Runtime<App>, name: &str) -> String {
    rt.state
        .store
        .all_named_queries()
        .iter()
        .find(|q| q.name == name)
        .map(|q| q.key.clone())
        .unwrap_or_else(|| panic!("no saved query {name}"))
}

fn connected() -> (Runtime<App>, TabId, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let mut rt = runtime();
    let tab = connect(&mut rt, sqlite_url(&dir));
    (rt, tab, dir)
}

fn set(rt: &mut Runtime<App>, tab: TabId, text: &str, caret: usize) {
    let text = text.to_string();
    rt.update(move |s, _| {
        let q = s.query_mut(tab).unwrap();
        q.set_text(text);
        q.editor.set_caret(caret);
    });
}

fn idle(rt: &mut Runtime<App>, tab: TabId) {
    wait(rt, "the run", move |s| {
        s.query(tab).is_some_and(|q| !q.is_running())
    });
}

/// How the run ended: the rows of every outcome (`None` for a statement
/// without columns), or the refusal's text.
#[derive(Debug, PartialEq)]
enum Ended {
    Rows(Vec<Vec<Vec<Option<String>>>>),
    Refused(String),
    Plan,
    Nothing,
}

fn ended(rt: &Runtime<App>, tab: TabId) -> Ended {
    let q = rt.state.query(tab).unwrap();
    if let Some(f) = &q.failed {
        return Ended::Refused(f.error.to_string());
    }
    match &q.output {
        Output::Results {
            outcomes,
            failure: None,
            ..
        } => Ended::Rows(
            outcomes
                .iter()
                .map(|o| match o {
                    crate::query::Outcome::Rows(rs) => rs.rows.clone(),
                    crate::query::Outcome::Done { .. } => Vec::new(),
                })
                .collect(),
        ),
        Output::Results {
            failure: Some(f), ..
        }
        | Output::Failed(f) => Ended::Refused(f.error.to_string()),
        Output::Plan(_) => Ended::Plan,
        Output::Nothing => Ended::Nothing,
    }
}

fn cell(s: &str) -> Vec<Option<String>> {
    vec![Some(s.to_string())]
}

#[derive(Clone, Copy, Debug)]
enum How {
    Run,
    RunAll,
    RunSelection,
    Explain,
}

/// Run `how` with the caret at `caret` (or the whole text selected).
fn act(rt: &mut Runtime<App>, tab: TabId, how: How, caret: usize) {
    rt.update(move |s, tx| {
        let q = s.query_mut(tab).unwrap();
        match how {
            How::RunSelection => {
                let end = q.text().len();
                q.editor.set_selection(0, end);
            }
            _ => q.editor.set_caret(caret),
        }
        match how {
            How::Run | How::RunSelection => crate::query::run::run_current(s, tab, tx),
            How::RunAll => crate::query::run::run_all(s, tab, tx),
            How::Explain => crate::query::run::explain(s, tab, false, tx),
        }
    });
    idle(rt, tab);
}

// ----- 1. every reserved word stays SQL -----

#[test]
fn a_saved_query_named_like_sql_is_never_called_by_that_name() {
    let (mut rt, tab, _dir) = connected();
    for word in ["vacuum", "copy", "use", "table", "pragma", "values", "kill"] {
        save(&mut rt, word, "select 'saved' as w");
    }
    // Here they are SQL: the saved query is not what runs.
    run_all(&mut rt, tab, "create table t (x integer);");
    run_all(&mut rt, tab, "pragma table_info(t)");
    let Ended::Rows(r) = ended(&rt, tab) else {
        panic!("{:?}", ended(&rt, tab))
    };
    assert_eq!(r[0][0][1], Some("x".to_string()), "PRAGMA ran: {r:?}");
    run_all(&mut rt, tab, "values (41)");
    assert_eq!(ended(&rt, tab), Ended::Rows(vec![cell_rows("41")]));
    run_all(&mut rt, tab, "vacuum");
    assert_eq!(ended(&rt, tab), Ended::Rows(vec![vec![]]));
}

fn cell_rows(s: &str) -> Vec<Vec<Option<String>>> {
    vec![cell(s)]
}

// ----- 2. a saved query that stands for no statement -----

#[test]
fn a_saved_query_with_no_statement_runs_nothing_and_keeps_the_results() {
    let (mut rt, tab, _dir) = connected();
    save(&mut rt, "note", "-- only a comment");
    save(&mut rt, "echo", "$*");
    run_all(&mut rt, tab, "select 7 as seven");
    let kept = ended(&rt, tab);
    assert_eq!(kept, Ended::Rows(vec![cell_rows("7")]));
    let history = rt.state.history.len();
    for text in ["note", "echo"] {
        for how in [How::Run, How::RunAll, How::Explain] {
            set(&mut rt, tab, text, text.len());
            rt.state.notices.dismiss_titled("Nothing to run");
            act(&mut rt, tab, how, text.len());
            assert!(
                rt.state
                    .notices
                    .items()
                    .iter()
                    .any(|n| n.title == "Nothing to run"),
                "{text} {how:?}: a notice says nothing ran"
            );
            assert_eq!(ended(&rt, tab), kept, "{text} {how:?}: results are kept");
            assert_eq!(rt.state.history.len(), history, "{text} {how:?}");
            assert!(!rt.state.query(tab).unwrap().is_running());
        }
    }
}

// ----- 3. picking never overwrites another saved query -----

#[test]
fn picking_a_saved_query_in_a_tab_bound_to_another_opens_a_new_tab() {
    let (mut rt, tab, _dir) = connected();
    let aaa = save(&mut rt, "aaa", "select 'aaa'");
    let bbb = save(&mut rt, "bbb", "select 'bbb'");
    rt.update(move |s, _| crate::settings::saved_queries::edit_saved_query(s, &aaa));
    let bound = rt.state.active_tab;
    assert_ne!(bound, tab);
    set(&mut rt, bound, "", 0);
    let tabs = rt.state.tabs.len();
    let bbb_key = bbb.clone();
    rt.update(move |s, _| crate::files::use_saved_query(s, bound, &bbb_key));

    assert_eq!(
        rt.state.tabs.len(),
        tabs + 1,
        "the pick got a tab of its own"
    );
    let new = rt.state.tabs.last().unwrap().id;
    let q = rt.state.query(new).unwrap();
    assert_eq!(q.text(), "select 'bbb'");
    assert!(q.target.is_none(), "the new tab is bound to nothing");
    let old = rt.state.query(bound).unwrap();
    assert_eq!(old.text(), "", "the bound tab is untouched");
    assert!(old.target.is_some());
    assert_eq!(
        rt.state
            .store
            .saved_query(&key_of(&rt, "aaa"))
            .unwrap()
            .query,
        "select 'aaa'"
    );
}

#[test]
fn picking_a_saved_query_in_a_restored_draft_that_has_a_file_opens_a_new_tab() {
    let (mut rt, tab, _dir) = connected();
    let bbb = save(&mut rt, "bbb", "select 'bbb'");
    rt.update(move |s, _| {
        s.query_mut(tab).unwrap().pending_file = Some("/tmp/restored-draft.sql".into());
    });
    let tabs = rt.state.tabs.len();
    rt.update(move |s, _| crate::files::use_saved_query(s, tab, &bbb));
    assert_eq!(rt.state.tabs.len(), tabs + 1);
    assert_eq!(rt.state.query(tab).unwrap().text(), "");
    let new = rt.state.tabs.last().unwrap().id;
    assert_eq!(rt.state.query(new).unwrap().text(), "select 'bbb'");
}

// ----- 4. the palette and the connection -----

#[test]
fn the_palette_puts_a_saved_query_in_a_tab_of_its_own_connection() {
    let dir = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    let mut rt = runtime();
    let tab_a = connect(&mut rt, sqlite_url(&dir));
    let url = sqlite_url(&other);
    rt.update(move |s, _| crate::conns::connect(s, ConnectRequest::url(url), "other.db".into()));
    wait(&mut rt, "the second connection", |s| {
        s.conns.len() == 2 && s.conns.iter().all(|c| c.tables().is_some())
    });
    let (a, b) = (rt.state.conns[0].id, rt.state.conns[1].id);
    let tab_b = rt.state.active_tab;
    assert_eq!(rt.state.query(tab_a).unwrap().conn, Some(a));
    assert_eq!(rt.state.query(tab_b).unwrap().conn, Some(b));
    let scope = rt.state.conns[0].summary.query_scope.clone().unwrap();
    rt.state
        .store
        .update_named_query(
            None,
            "only_a",
            "select 'a'",
            NamedQueryScope::Session(scope),
            None,
        )
        .unwrap();
    // The palette lists connection A's queries while the open tab is B's.
    rt.update(move |s, _| {
        s.active_conn = Some(a);
        s.active_tab = tab_b;
    });
    let tabs = rt.state.tabs.len();
    rt.update(|s, tx| crate::palette::run_label(s, "only_a", tx));
    assert_eq!(rt.state.query(tab_b).unwrap().text(), "", "B is untouched");
    assert_eq!(rt.state.tabs.len(), tabs + 1);
    let new = rt.state.tabs.last().unwrap().id;
    let q = rt.state.query(new).unwrap();
    assert_eq!(q.conn, Some(a));
    assert_eq!(q.text(), "select 'a'");
}

// ----- 5. names that cannot be typed as a call -----

#[test]
fn a_name_that_is_not_one_word_is_inserted_as_its_sql_and_not_offered() {
    let (mut rt, tab, _dir) = connected();
    save(&mut rt, "Active", "select 'the other one'");
    let active_users = save(&mut rt, "Active users", "select 1 where 'x' = '$1'");
    rt.update(move |s, _| {
        s.query_mut(tab).unwrap().set_text("");
        crate::files::use_saved_query(s, tab, &active_users);
    });
    assert_eq!(
        rt.state.query(tab).unwrap().text(),
        "select 1 where 'x' = '$1'",
        "typing `Active users` would call `Active` with an argument"
    );
    // Completion offers `Active`, never `Active users`.
    set(&mut rt, tab, "Act", 3);
    rt.update(move |s, _| completion::open(s, tab));
    let labels: Vec<String> = rt
        .state
        .query(tab)
        .unwrap()
        .completion
        .items
        .iter()
        .map(|c| c.label.clone())
        .collect();
    assert!(labels.contains(&"Active".to_string()), "{labels:?}");
    assert!(!labels.contains(&"Active users".to_string()), "{labels:?}");
}

#[test]
fn a_saved_query_of_another_connection_is_inserted_as_its_sql() {
    let (mut rt, tab, _dir) = connected();
    let theirs = rt
        .state
        .store
        .update_named_query(
            None,
            "theirs",
            "select '$1'",
            NamedQueryScope::Session("somewhere/else".into()),
            None,
        )
        .map(|_| key_of(&rt, "theirs"))
        .unwrap();
    rt.update(move |s, _| {
        s.query_mut(tab).unwrap().set_text("");
        crate::files::use_saved_query(s, tab, &theirs);
    });
    assert_eq!(rt.state.query(tab).unwrap().text(), "select '$1'");
}

// ----- 7. a call after a blank line -----

const PEOPLE: &str = "create table people (id integer, count_people integer);\n\
    insert into people values (1, 10), (2, 20);";

fn people() -> (Runtime<App>, TabId, tempfile::TempDir) {
    let (mut rt, tab, dir) = connected();
    run_all(&mut rt, tab, PEOPLE);
    save(&mut rt, "count_people", "select count(*) from people");
    (rt, tab, dir)
}

fn count_rows(rt: &mut Runtime<App>, tab: TabId) -> String {
    run_all(rt, tab, "select count(*) from people");
    match ended(rt, tab) {
        Ended::Rows(r) => r[0][0][0].clone().unwrap(),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_call_after_a_blank_line_next_to_a_read_is_its_own_statement() {
    let (mut rt, tab, _dir) = people();
    let text = "select 1 as one\n\ncount_people";
    let second = text.len() - 3;
    // Caret in each paragraph: Run runs the paragraph it is in.
    set(&mut rt, tab, text, 3);
    act(&mut rt, tab, How::Run, 3);
    assert_eq!(ended(&rt, tab), Ended::Rows(vec![cell_rows("1")]));
    act(&mut rt, tab, How::Run, second);
    assert_eq!(ended(&rt, tab), Ended::Rows(vec![cell_rows("2")]));
    // Run all and Run selection run both, in order.
    for how in [How::RunAll, How::RunSelection] {
        act(&mut rt, tab, how, 0);
        assert_eq!(
            ended(&rt, tab),
            Ended::Rows(vec![cell_rows("1"), cell_rows("2")]),
            "{how:?}"
        );
    }
    // Explain follows the caret too.
    for caret in [3, second] {
        act(&mut rt, tab, How::Explain, caret);
        assert_eq!(ended(&rt, tab), Ended::Plan, "caret {caret}");
    }
}

#[test]
fn a_call_after_a_blank_line_next_to_a_write_is_refused_and_nothing_is_sent() {
    let (mut rt, tab, _dir) = people();
    for text in [
        "delete from people\n\ncount_people",
        "count_people\n\ndelete from people",
        "select 1\n\ncount_people\n\ndelete from people",
    ] {
        for caret in [0, text.len() / 2, text.len()] {
            for how in [How::Run, How::RunAll, How::RunSelection, How::Explain] {
                set(&mut rt, tab, text, caret);
                let before = rt.state.history.len();
                act(&mut rt, tab, how, caret);
                let Ended::Refused(message) = ended(&rt, tab) else {
                    panic!("{text:?} {how:?} caret {caret}: a refusal expected")
                };
                assert!(
                    message.contains("must be a statement of its own")
                        && message.contains("only remove the blank line"),
                    "{message}"
                );
                assert_eq!(rt.state.history.len(), before, "{text:?} {how:?}");
            }
        }
    }
    assert_eq!(
        count_rows(&mut rt, tab),
        "2",
        "the DELETE never reached the database"
    );
}

#[test]
fn a_call_between_the_halves_of_a_statement_is_just_a_column() {
    let (mut rt, tab, _dir) = people();
    let text = "select id,\n\ncount_people\n\nfrom people order by id";
    for how in [How::Run, How::RunAll, How::RunSelection] {
        set(&mut rt, tab, text, text.len());
        act(&mut rt, tab, how, text.len());
        let Ended::Rows(r) = ended(&rt, tab) else {
            panic!("{how:?}: {:?}", ended(&rt, tab))
        };
        assert_eq!(
            r,
            vec![vec![
                vec![Some("1".into()), Some("10".into())],
                vec![Some("2".into()), Some("20".into())]
            ]],
            "{how:?}"
        );
    }
}

// ----- 9, 10, 11: the hint under the caret -----

fn typing(rt: &mut Runtime<App>, tab: TabId, text: &str, caret: usize) {
    set(rt, tab, text, caret);
    rt.update(move |s, _| {
        let q = s.query_mut(tab).unwrap();
        q.editor.focused = true;
        q.completion.close();
    });
}

fn card(rt: &Runtime<App>, tab: TabId) -> Option<(String, usize)> {
    let q = rt.state.query(tab).unwrap();
    completion::call_at_caret(&rt.state, q).map(|c| (c.query.name, c.argument))
}

#[test]
fn a_call_above_does_not_speak_for_the_line_being_typed() {
    let (mut rt, tab, _dir) = connected();
    save(&mut rt, "cnt", "select count(*) from t where x = $1");
    typing(&mut rt, tab, "cnt 1\n\nsel", "cnt 1\n\nsel".len());
    assert_eq!(card(&rt, tab), None);
    rt.update(move |s, _| completion::open(s, tab));
    assert!(
        rt.state.query(tab).unwrap().completion.open,
        "`sel` is completed like any word"
    );
    typing(&mut rt, tab, "cnt 1\ncnt ", "cnt 1\ncnt ".len());
    assert_eq!(card(&rt, tab), Some(("cnt".into(), 1)));
}

#[test]
fn the_card_lights_the_argument_the_caret_is_in() {
    let (mut rt, tab, _dir) = connected();
    save(&mut rt, "app", "select '$1', '$2'");
    save(&mut rt, "none", "select 1");
    save(&mut rt, "more", "select $1, $*");
    let cases: &[(&str, usize, Option<(&str, usize)>)] = &[
        ("app my_app ", 11, Some(("app", 2))),
        ("app ", 4, Some(("app", 1))),
        ("app my_app", 10, Some(("app", 1))),
        (r#"app "my app" "#, 13, Some(("app", 2))),
        (r#"app "my app""#, 8, Some(("app", 1))),
        ("app a b c", 6, Some(("app", 2))),
        ("app my_app\napp x ", 17, Some(("app", 2))),
        ("select 1;\napp ", 14, Some(("app", 1))),
        ("more 1 2 3 ", 11, Some(("more", 4))),
        ("none ", 5, None),
        ("app", 3, None),
    ];
    for (text, caret, want) in cases {
        typing(&mut rt, tab, text, *caret);
        let want = want.map(|(n, a)| (n.to_string(), a));
        assert_eq!(card(&rt, tab), want, "{text:?} at {caret}");
    }
    // A selection shows no card.
    typing(&mut rt, tab, "app my_app ", 11);
    rt.update(move |s, _| s.query_mut(tab).unwrap().editor.set_selection(0, 5));
    assert_eq!(card(&rt, tab), None);
}

#[test]
fn the_card_reads_one_saved_query_per_frame_not_all_of_them() {
    let (mut rt, tab, _dir) = connected();
    for n in 0..200 {
        let sql = format!(
            "select {n} as v, '$1' as a, '$2' as b\n-- {}",
            "padding ".repeat(60)
        );
        rt.state
            .store
            .update_named_query(
                None,
                &format!("saved_{n:03}"),
                &sql,
                NamedQueryScope::Global,
                None,
            )
            .unwrap();
    }
    rt.frame(1.0 / 60.0);
    typing(&mut rt, tab, "saved_123 x ", 12);
    for _ in 0..20 {
        assert_eq!(card(&rt, tab), Some(("saved_123".into(), 2)));
    }
    let read = rt.state.query(tab).unwrap().completion.signatures_read();
    assert_eq!(read, 1, "only the query at the caret is read, and once");
}

#[test]
fn esc_hides_the_card_for_that_call_only() {
    let (mut rt, tab, _dir) = connected();
    save(&mut rt, "app", "select '$1'");
    save(&mut rt, "second", "select '$1'");
    typing(&mut rt, tab, "app a\n\nsecond b", 5);
    rt.update(move |s, _| assert!(completion::hide_hint(s, tab)));
    assert_eq!(card(&rt, tab), None, "hidden under the caret");
    // The caret leaves the call; an edit elsewhere resets the memory.
    rt.update(move |s, _| {
        s.query_mut(tab).unwrap().editor.set_caret(0);
        s.query_mut(tab)
            .unwrap()
            .editor
            .set_caret("app a\n\n".len() + 7);
        assert!(completion::reset_hidden_hint(s, tab));
    });
    assert_eq!(card(&rt, tab).map(|c| c.0), Some("second".into()));
    rt.update(move |s, _| {
        s.query_mut(tab).unwrap().editor.set_caret(5);
    });
    assert_eq!(
        card(&rt, tab).map(|c| c.0),
        Some("app".into()),
        "coming back to the first call shows its card again"
    );
}

// ----- 12–14: geometry -----

const SIZES: [(f32, f32); 4] = [
    (800.0, 600.0),
    (900.0, 600.0),
    (1000.0, 700.0),
    (1440.0, 900.0),
];

fn inside(rect: [f32; 4], size: (f32, f32)) -> bool {
    rect[0] >= 0.0 && rect[1] >= 0.0 && rect[0] + rect[2] <= size.0 && rect[1] + rect[3] <= size.1
}

#[test]
fn the_cards_stay_inside_the_window_and_never_take_a_press() {
    for dark in [true, false] {
        for size in SIZES {
            for (scene, key) in [
                ("saved-call", "saved-hint"),
                ("saved-complete", "saved-card-beside"),
            ] {
                let rt = scene_runtime(scene, size, 1.0, dark);
                let rect = rect_of(&rt, key);
                assert!(inside(rect, size), "{scene} {size:?}: {rect:?}");
                let info = rt
                    .elements()
                    .into_iter()
                    .find(|e| !e.exiting && e.key.as_deref() == Some(key))
                    .unwrap();
                assert!(info.inert, "{key} lets clicks through to the editor");
                // Its text stays inside the card, whatever the SQL.
                let past: Vec<_> = rt
                    .elements()
                    .into_iter()
                    .filter(|e| {
                        !e.exiting
                            && e.path.contains(key)
                            && e.rect[0] + e.rect[2] > rect[0] + rect[2] + 0.5
                    })
                    .map(|e| e.path)
                    .collect();
                assert!(past.is_empty(), "{scene} {size:?}: past the card: {past:?}");
                if key == "saved-card-beside" {
                    let list = rect_of(&rt, "completion-content");
                    assert!(
                        rect[0] >= list[0] + list[2] - 0.5 || rect[0] + rect[2] <= list[0] + 0.5,
                        "{size:?}: the card {rect:?} overlaps the list {list:?}"
                    );
                }
            }
        }
    }
}

#[test]
fn the_editing_chip_gives_way_on_a_narrow_toolbar() {
    for size in SIZES {
        let mut rt = scene_runtime("saved-edit", size, 1.0, true);
        rt.update(|s, _| {
            if let Some(crate::tabs::TabKind::Query(q)) =
                s.tabs.iter_mut().map(|t| &mut t.kind).last()
            {
                if let Some(crate::query::SaveTarget::Saved { name, .. }) = &mut q.target {
                    *name = "a_saved_query_with_a_really_quite_long_name_indeed".into();
                }
            }
        });
        rt.frame(1.0 / 60.0);
        let chip = rect_of(&rt, "editing-chip");
        let run = rect_of(&rt, "run");
        assert!(inside(chip, size), "{size:?}: {chip:?}");
        assert!(
            chip[0] + chip[2] <= run[0],
            "{size:?}: the chip {chip:?} runs into Run {run:?}"
        );
    }
}

#[test]
fn the_editing_chip_names_the_save_shortcut_of_the_platform() {
    let rt = scene_runtime("saved-edit", (1440.0, 900.0), 1.0, true);
    let help = rt
        .elements()
        .into_iter()
        .find(|e| e.key.as_deref() == Some("editing-chip"))
        .and_then(|e| e.help)
        .expect("the chip explains itself");
    let shortcut = crate::commands::Command::SaveQuery.shortcut().unwrap();
    assert!(help.contains(&format!("({shortcut})")), "{help}");
    if shortcut != "⌘S" {
        assert!(!help.contains('⌘'), "{help}");
    }
}

#[test]
fn a_long_scope_does_not_crush_the_name_in_the_saved_list() {
    let rt = scene_runtime("saved-queries", (1440.0, 900.0), 1.0, true);
    let name = rect_of(&rt, "saved-row-name:is_django_migration_applied");
    let scope = rect_of(&rt, "saved-row-scope:is_django_migration_applied");
    assert!(scope[2] <= 96.5, "the scope chip is capped: {scope:?}");
    assert!(name[2] >= 150.0, "the name keeps its room: {name:?}");
    assert!(name[0] + name[2] <= scope[0] + 0.5, "{name:?} vs {scope:?}");
}

// ----- 16. "semicolons only" -----

fn semicolons(rt: &mut Runtime<App>) {
    rt.update(|s, _| {
        s.prefs.state.statement_separators =
            dbcrust_gui_core::gui_state::StatementSeparators::SemicolonsOnly;
    });
}

#[test]
fn picking_a_saved_query_in_semicolons_mode_ends_the_statement_before_it() {
    let (mut rt, tab, _dir) = connected();
    semicolons(&mut rt);
    let par = save(&mut rt, "par", "select '$1' as v");
    for (before, want) in [
        ("select 1", "select 1;\n\npar "),
        ("select 1;", "select 1;\n\npar "),
        ("select 1 -- note", "select 1 -- note\n;\n\npar "),
        ("select 1;\n", "select 1;\n\npar "),
        ("select 1; -- done", "select 1; -- done\n\npar "),
    ] {
        let key = par.clone();
        let text = before.to_string();
        rt.update(move |s, _| {
            let q = s.query_mut(tab).unwrap();
            q.set_text(text);
            crate::files::use_saved_query(s, tab, &key);
        });
        assert_eq!(rt.state.query(tab).unwrap().text(), want, "{before:?}");
    }
    // What follows must not run into the call.
    let key = par.clone();
    rt.update(move |s, _| {
        let q = s.query_mut(tab).unwrap();
        q.set_text("select 1\n\nselect 2");
        q.editor.set_caret(8);
        crate::files::use_saved_query(s, tab, &key);
    });
    assert_eq!(
        rt.state.query(tab).unwrap().text(),
        "select 1;\n\npar ;\n\nselect 2"
    );
    // And the text runs: the call is a statement of its own.
    set(
        &mut rt,
        tab,
        "select 1;\n\npar x",
        "select 1;\n\npar x".len(),
    );
    act(&mut rt, tab, How::RunAll, 0);
    assert_eq!(
        ended(&rt, tab),
        Ended::Rows(vec![cell_rows("1"), cell_rows("x")])
    );
}

// ----- 18. no saved queries, nothing changes -----

#[test]
fn without_saved_queries_sql_runs_exactly_as_written() {
    let (mut rt, tab, _dir) = connected();
    assert!(rt.state.store.all_named_queries().is_empty());
    run_all(&mut rt, tab, "select 1 as a\n\nselect 2 as b");
    assert_eq!(
        ended(&rt, tab),
        Ended::Rows(vec![cell_rows("1"), cell_rows("2")])
    );
    let _ = GuiError::Cancelled { abandoned: false };
}

// ----- 23. results and switching -----

#[test]
fn running_again_replaces_the_results_and_a_refusal_keeps_them() {
    let (mut rt, tab, _dir) = people();
    save(&mut rt, "needs_one", "select $1");
    set(&mut rt, tab, "select 1 as v", 0);
    act(&mut rt, tab, How::Run, 0);
    assert_eq!(ended(&rt, tab), Ended::Rows(vec![cell_rows("1")]));
    set(&mut rt, tab, "select 2 as v", 0);
    act(&mut rt, tab, How::Run, 0);
    assert_eq!(
        ended(&rt, tab),
        Ended::Rows(vec![cell_rows("2")]),
        "a new run replaces the old rows"
    );
    set(&mut rt, tab, "needs_one", 0);
    act(&mut rt, tab, How::Run, 0);
    let q = rt.state.query(tab).unwrap();
    assert!(q.failed.is_some(), "the refusal is recorded");
    let Output::Results { outcomes, .. } = &q.output else {
        panic!("the earlier results stay: {:?}", q.output)
    };
    assert_eq!(outcomes.len(), 1);
}
