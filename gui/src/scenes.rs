//! Headless scenes (`dbcrust-gui --snap out.png --scene query`): the app in a
//! given state with demo data — a small shop database — and nothing read
//! from or written to the user's files. They are what the documentation's
//! screenshots and the visual checks render.

use crate::app::App;
use crate::conns::{Details, SchemaState};
use crate::query::{Outcome, Output};
use crate::tabs::TabKind;
use dbcrust_gui_core::dbcrust_core::model::{
    CheckConstraintInfo, ColumnInfo, ForeignKeyInfo, IndexInfo, ReferencedByInfo,
};
use dbcrust_gui_core::launcher::{DockerListState, EnvColor, EnvTag};
use dbcrust_gui_core::store::SessionEntry;
use dbcrust_gui_core::types::{ExplainRaw, ResultSet, TableDetails, TableEntry, TableKind};
use dbcrust_gui_core::{ConnectionId, ConnectionSummary, DatabaseType};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

/// Scene names kept available for `--list-scenes` even in release builds
/// compiled without the `tooling` feature (where `SCENES` builders are stripped).
pub const SCENE_NAMES: &[&str] = &[
    "home",
    "home-new",
    "home-first-run",
    "home-docker-failed",
    "query",
    "explorer",
    "query-statements",
    "query-error",
    "explain",
    "inspector",
    "settings",
    "settings-general",
    "first-close",
    "saved-queries",
    "palette",
    "saved-call",
    "saved-complete",
    "saved-edit",
    "secrets-unlock",
    "secrets-create",
];

pub const SCENES: &[(&str, fn(&mut App))] = &[
    ("home", home),
    ("home-new", home_new),
    ("home-first-run", first_run),
    ("home-docker-failed", home_docker_failed),
    ("query", query),
    ("explorer", explorer),
    ("query-statements", query_statements),
    ("query-error", query_error),
    ("explain", explain),
    ("inspector", inspector),
    ("settings", settings),
    ("settings-general", settings_general),
    ("first-close", first_close),
    ("saved-queries", saved_queries),
    ("palette", palette),
    ("saved-call", saved_call),
    ("saved-complete", saved_complete),
    ("saved-edit", saved_edit),
    ("secrets-unlock", secrets_unlock),
    ("secrets-create", secrets_create),
];

fn entry(schema: &str, name: &str, kind: TableKind) -> TableEntry {
    TableEntry {
        schema: Some(schema.into()),
        name: name.into(),
        kind,
        owner: None,
    }
}

fn tables() -> Vec<TableEntry> {
    vec![
        entry("public", "categories", TableKind::Table),
        entry("public", "customers", TableKind::Table),
        entry("public", "order_items", TableKind::Table),
        entry("public", "orders", TableKind::Table),
        entry("public", "products", TableKind::Table),
        entry("public", "revenue_by_month", TableKind::View),
        entry("analytics", "daily_sessions", TableKind::Table),
        entry("analytics", "funnel_steps", TableKind::MaterializedView),
    ]
}

fn summary(
    label: &str,
    db: DatabaseType,
    url: &str,
    host: &str,
    port: u16,
    database: &str,
) -> ConnectionSummary {
    ConnectionSummary {
        id: ConnectionId::next(),
        db_type: db,
        database: database.into(),
        host: host.into(),
        port,
        user: "analyst".into(),
        display_url: url.into(),
        label: label.into(),
        session_name: Some(label.into()),
        read_only: false,
        query_scope: None,
    }
}

fn col(name: &str, ty: &str, nullable: bool, default: Option<&str>) -> ColumnInfo {
    ColumnInfo {
        name: name.into(),
        data_type: ty.into(),
        collation: String::new(),
        nullable,
        default_value: default.map(String::from),
        enum_values: None,
    }
}

fn orders_details() -> TableDetails {
    TableDetails {
        name: "orders".into(),
        schema: "public".into(),
        full_name: "public.orders".into(),
        columns: vec![
            col("id", "bigint", false, Some("nextval('orders_id_seq'::regclass)")),
            col("customer_id", "bigint", false, None),
            ColumnInfo { enum_values: Some(vec!["pending".into(), "paid".into(), "shipped".into(), "cancelled".into()]), ..col("status", "order_status", false, Some("'pending'::order_status")) },
            col("total", "numeric(12,2)", false, Some("0")),
            col("currency", "char(3)", false, Some("'EUR'")),
            col("placed_at", "timestamp with time zone", false, Some("now()")),
            col("shipped_at", "timestamp with time zone", true, None),
            col("notes", "text", true, None),
        ],
        indexes: vec![
            IndexInfo { name: "orders_pkey".into(), index_type: "btree".into(), is_primary: true, is_unique: true, predicate: None, definition: "CREATE UNIQUE INDEX orders_pkey ON public.orders USING btree (id)".into(), constraint_def: None },
            IndexInfo { name: "orders_customer_idx".into(), index_type: "btree".into(), is_primary: false, is_unique: false, predicate: None, definition: "CREATE INDEX orders_customer_idx ON public.orders USING btree (customer_id)".into(), constraint_def: None },
            IndexInfo { name: "orders_open_idx".into(), index_type: "btree".into(), is_primary: false, is_unique: false, predicate: Some("status <> 'cancelled'".into()), definition: "CREATE INDEX orders_open_idx ON public.orders USING btree (placed_at) WHERE status <> 'cancelled'".into(), constraint_def: None },
        ],
        check_constraints: vec![CheckConstraintInfo { name: "orders_total_check".into(), definition: "CHECK (total >= 0)".into() }],
        foreign_keys: vec![ForeignKeyInfo { name: "orders_customer_id_fkey".into(), definition: "FOREIGN KEY (customer_id) REFERENCES customers(id) ON DELETE RESTRICT".into() }],
        referenced_by: vec![ReferencedByInfo { schema: "public".into(), table: "order_items".into(), constraint_name: "order_items_order_id_fkey".into(), definition: "FOREIGN KEY (order_id) REFERENCES orders(id) ON DELETE CASCADE".into() }],
        nested_field_details: HashMap::new(),
    }
}

/// Two open connections (a PostgreSQL shop, a SQLite file) and saved and
/// recent entries on the Connections page.
fn seed(s: &mut App) {
    let shop = summary(
        "shop-prod",
        DatabaseType::PostgreSQL,
        "postgres://analyst@db.shop.internal:5432/shop",
        "db.shop.internal",
        5432,
        "shop",
    );
    let local = summary(
        "events.db",
        DatabaseType::SQLite,
        "sqlite:///Users/me/data/events.db",
        "",
        0,
        "events.db",
    );
    let shop_id = crate::conns::register(
        s,
        None,
        shop,
        None,
        Some(EnvTag {
            label: "Production".into(),
            color: EnvColor::Red,
        }),
    );
    let local_id = crate::conns::register(
        s,
        None,
        local,
        None,
        Some(EnvTag {
            label: "Local".into(),
            color: EnvColor::Green,
        }),
    );
    for (id, list) in [
        (shop_id, tables()),
        (
            local_id,
            vec![
                TableEntry {
                    schema: None,
                    name: "events".into(),
                    kind: TableKind::Table,
                    owner: None,
                },
                TableEntry {
                    schema: None,
                    name: "sessions".into(),
                    kind: TableKind::Table,
                    owner: None,
                },
            ],
        ),
    ] {
        if let Some(l) = s.conn_mut(id) {
            l.schema = SchemaState::Ready(Arc::new(list));
        }
    }
    if let Some(l) = s.conn_mut(shop_id) {
        l.details
            .insert("orders".into(), Details::Ready(Arc::new(orders_details())));
    }
    s.explorer
        .open
        .insert(format!("c{}|t:public.orders", shop_id.as_u64()));
    s.explorer.closed.insert(format!("c{}", local_id.as_u64()));
    s.active_conn = Some(shop_id);
    // Close the blank tabs the connections opened.
    s.tabs
        .retain(|t| !matches!(&t.kind, TabKind::Query(q) if q.text().is_empty()));
    s.tab_mru.retain(|id| s.tabs.iter().any(|t| t.id == *id));
    s.home.sessions = vec![
        SessionEntry {
            name: "shop-prod".into(),
            target: "analyst@db.shop.internal:5432/shop".into(),
            db_type: DatabaseType::PostgreSQL,
            user: "analyst".into(),
            database: "shop".into(),
        },
        SessionEntry {
            name: "billing-staging".into(),
            target: "billing@staging.internal:3306/billing".into(),
            db_type: DatabaseType::MySQL,
            user: "billing".into(),
            database: "billing".into(),
        },
        SessionEntry {
            name: "events-clickhouse".into(),
            target: "default@ch.internal:8123/events".into(),
            db_type: DatabaseType::ClickHouse,
            user: "default".into(),
            database: "events".into(),
        },
        SessionEntry {
            name: "search-logs".into(),
            target: "es.internal:9200".into(),
            db_type: DatabaseType::Elasticsearch,
            user: String::new(),
            database: String::new(),
        },
    ];
    s.home.docker = DockerListState::Ready {
        containers: vec![
            dbcrust_gui_core::docker::DockerContainer {
                id: "1".into(),
                name: "shop-postgres".into(),
                image: "postgres:17".into(),
                status: "Up 3 hours".into(),
                db_type: Some(DatabaseType::PostgreSQL),
                host_port: Some(5432),
                container_port: Some(5432),
                running: true,
            },
            dbcrust_gui_core::docker::DockerContainer {
                id: "2".into(),
                name: "legacy-mongo".into(),
                image: "mongo:7".into(),
                status: "Exited (0) 2 days ago".into(),
                db_type: Some(DatabaseType::MongoDB),
                host_port: None,
                container_port: Some(27017),
                running: false,
            },
        ],
        context: Some("orbstack".into()),
    };
    let meta = |key: &str, label: &str, color: EnvColor| {
        let mut m = dbcrust_gui_core::launcher::ConnectionMeta::new(key);
        m.set_env(Some(EnvTag {
            label: label.into(),
            color,
        }));
        m
    };
    s.home.launcher.set_meta(meta(
        &dbcrust_gui_core::launcher::session_key("shop-prod"),
        "Production",
        EnvColor::Red,
    ));
    s.home.launcher.set_meta(meta(
        &dbcrust_gui_core::launcher::session_key("billing-staging"),
        "Staging",
        EnvColor::Amber,
    ));
    s.home.selected = Some(dbcrust_gui_core::launcher::session_key("shop-prod"));
    s.home.pane = crate::home::Pane::Details;
    s.home.form.name.focused = false;
}

fn home(s: &mut App) {
    seed(s);
    crate::tabs::show_home(s);
}

fn home_new(s: &mut App) {
    seed(s);
    crate::tabs::show_home(s);
    crate::home::open_new_form(s);
    s.home.form.name.replace_text("analytics".to_string());
    s.home
        .form
        .host
        .replace_text("db.analytics.internal".to_string());
    s.home.form.database.replace_text("warehouse".to_string());
    s.home.form.env = Some(EnvTag {
        label: "Staging".into(),
        color: EnvColor::Amber,
    });
}

fn first_run(_s: &mut App) {}

fn home_docker_failed(s: &mut App) {
    use dbcrust_gui_core::dbcrust_docker::docker_route::{RouteAttempt, RouteKind};
    seed(s);
    crate::tabs::show_home(s);
    let key = dbcrust_gui_core::launcher::docker_key("shop-postgres");
    s.home.filter = dbcrust_gui_core::launcher::Filter::Docker;
    s.home.selected = Some(key.clone());
    let failure = dbcrust_gui_core::docker::DockerFailure {
        container: "shop-postgres".into(),
        port: 5432,
        headline: "Couldn't reach “shop-postgres”".into(),
        explanation: "The database port isn't published on this computer, the container's network address isn't reachable from here (a VPN or Docker Desktop's VM), and forwarding through docker exec found no relay program in the image.".into(),
        attempts: vec![
            RouteAttempt { route: RouteKind::ContainerIp, target: "172.18.0.4:5432".into(), reason: "timed out after 2 s".into() },
            RouteAttempt { route: RouteKind::OrbstackDomain, target: "shop-postgres.orb.local:5432".into(), reason: "the name does not resolve".into() },
            RouteAttempt { route: RouteKind::ExecTunnel, target: "docker exec shop-postgres".into(), reason: "no perl, socat or nc in the image".into() },
        ],
        compose_example: "ports: [\"127.0.0.1::5432\"]".into(),
        compose_note: "Applying it recreates the container.".into(),
        message: String::new(),
    };
    crate::home::attempts::preview_failed(
        s,
        &key,
        "shop-postgres",
        "No route reached the container".into(),
        Some(failure),
    );
}

fn explorer(s: &mut App) {
    query(s);
    s.explorer.filter.replace_text("or".to_string());
    if let Some(id) = s.active_conn {
        s.explorer.selected = Some(format!("c{}|t:public.orders", id.as_u64()));
    }
}

const SHOWCASE: &str = "-- Best customers of the last 90 days
SELECT c.name,
       c.country,
       count(o.id)        AS orders,
       sum(o.total)       AS revenue,
       max(o.placed_at)   AS last_order
FROM customers c
JOIN orders o ON o.customer_id = c.id
WHERE o.placed_at > now() - interval '90 days'
  AND o.status <> 'cancelled'
GROUP BY c.id
ORDER BY revenue DESC
LIMIT 25;";

fn customers() -> ResultSet {
    let names = [
        ("Ada Lovelace", "GB", 42, "18 204.50"),
        ("Grace Hopper", "US", 37, "16 980.00"),
        ("Alan Turing", "GB", 33, "15 112.75"),
        ("Edsger Dijkstra", "NL", 29, "13 640.20"),
        ("Barbara Liskov", "US", 27, "12 905.10"),
        ("Donald Knuth", "US", 25, "11 870.00"),
        ("Margaret Hamilton", "US", 24, "11 402.35"),
        ("Leslie Lamport", "US", 22, "10 377.90"),
        ("Frances Allen", "US", 21, "9 954.00"),
        ("John Backus", "US", 19, "9 120.45"),
        ("Niklaus Wirth", "CH", 18, "8 760.30"),
        ("Tony Hoare", "GB", 17, "8 311.00"),
        ("Radia Perlman", "US", 16, "7 845.60"),
        ("Ken Thompson", "US", 15, "7 402.10"),
        ("Barbara Liskov Jr.", "US", 14, "6 990.00"),
        ("Bjarne Stroustrup", "DK", 13, "6 512.80"),
        ("Guido van Rossum", "NL", 12, "6 130.25"),
        ("Hedy Lamarr", "AT", 11, "5 780.00"),
        ("Katherine Johnson", "US", 10, "5 402.90"),
        ("Linus Torvalds", "FI", 9, "4 950.00"),
    ];
    ResultSet {
        columns: vec![
            "name".into(),
            "country".into(),
            "orders".into(),
            "revenue".into(),
            "last_order".into(),
        ],
        rows: names
            .iter()
            .enumerate()
            .map(|(i, (n, c, o, r))| {
                vec![
                    Some(n.to_string()),
                    if i == 7 { None } else { Some(c.to_string()) },
                    Some(o.to_string()),
                    Some(r.replace(' ', "")),
                    Some(format!(
                        "2026-11-0{} 1{}:2{}:0{}+00",
                        1 + i % 5,
                        i % 10,
                        i % 6,
                        i % 9
                    )),
                ]
            })
            .collect(),
        elapsed: Duration::from_millis(38),
        auto_limit: None,
        cut_while_reading: false,
        sql: SHOWCASE.into(),
    }
}

fn query(s: &mut App) {
    seed(s);
    let conn = s.active_conn;
    let tab = crate::tabs::open_query(s, conn, Some("Top customers".into()), SHOWCASE.into());
    if let Some(q) = s.query_mut(tab) {
        q.editor.set_caret(40);
        let rs = Arc::new(customers());
        q.grid.reset(&rs);
        q.grid.cursor = Some((1, 3));
        q.ran = Some((q.editor.text.clone(), conn));
        q.output = Output::Results {
            outcomes: vec![Outcome::Rows(rs)],
            failure: None,
            shown: 0,
            total_elapsed: Duration::from_millis(41),
        };
    }
    crate::tabs::open_query(s, conn, Some("Scratch".into()), "select 1;".into());
    crate::tabs::activate(s, tab);
}

fn query_statements(s: &mut App) {
    query(s);
    let tab = s.active_tab;
    if let Some(q) = s.query_mut(tab) {
        q.set_text("select count(*) from orders;\n\nselect status, count(*)\nfrom orders\ngroup by status;\n\nselect * from customers where country = 'NL';");
        q.editor.set_caret(45);
    }
}

fn query_error(s: &mut App) {
    query(s);
    let tab = s.active_tab;
    if let Some(q) = s.query_mut(tab) {
        q.set_text("select name, revenu from customers;");
        q.output = Output::Failed(crate::query::Failure {
            error: dbcrust_gui_core::GuiError::Query("ERROR:  column \"revenu\" does not exist\nLINE 1: select name, revenu from customers;\n                     ^\nHINT:  Perhaps you meant to reference the column \"customers.revenue\".".into()),
            sql: "select name, revenu from customers;".into(),
            saved: None,
        });
    }
}

const PLAN: &str = r#"[{"Plan":{"Node Type":"Limit","Startup Cost":2894.12,"Total Cost":2894.18,"Plan Rows":25,"Plan Width":72,"Actual Startup Time":41.2,"Actual Total Time":41.3,"Actual Rows":25,"Actual Loops":1,"Plans":[{"Node Type":"Sort","Parent Relationship":"Outer","Startup Cost":2894.12,"Total Cost":2896.6,"Plan Rows":990,"Plan Width":72,"Actual Startup Time":41.2,"Actual Total Time":41.25,"Actual Rows":25,"Actual Loops":1,"Sort Key":["(sum(o.total)) DESC"],"Sort Method":"top-N heapsort","Sort Space Used":28,"Sort Space Type":"Memory","Plans":[{"Node Type":"Aggregate","Strategy":"Hashed","Parent Relationship":"Outer","Startup Cost":2850.0,"Total Cost":2866.1,"Plan Rows":990,"Plan Width":72,"Actual Startup Time":39.8,"Actual Total Time":40.6,"Actual Rows":1204,"Actual Loops":1,"Group Key":["c.id"],"Plans":[{"Node Type":"Hash Join","Parent Relationship":"Outer","Join Type":"Inner","Startup Cost":38.5,"Total Cost":2601.3,"Plan Rows":33160,"Plan Width":46,"Actual Startup Time":1.1,"Actual Total Time":31.9,"Actual Rows":31988,"Actual Loops":1,"Hash Cond":"(o.customer_id = c.id)","Plans":[{"Node Type":"Seq Scan","Parent Relationship":"Outer","Relation Name":"orders","Alias":"o","Startup Cost":0.0,"Total Cost":2471.0,"Plan Rows":33160,"Plan Width":22,"Actual Startup Time":0.02,"Actual Total Time":22.4,"Actual Rows":31988,"Actual Loops":1,"Filter":"((status <> 'cancelled'::order_status) AND (placed_at > (now() - '90 days'::interval)))","Rows Removed by Filter":68012},{"Node Type":"Hash","Parent Relationship":"Inner","Startup Cost":26.0,"Total Cost":26.0,"Plan Rows":1000,"Plan Width":32,"Actual Startup Time":1.0,"Actual Total Time":1.0,"Actual Rows":1000,"Actual Loops":1,"Plans":[{"Node Type":"Seq Scan","Parent Relationship":"Outer","Relation Name":"customers","Alias":"c","Startup Cost":0.0,"Total Cost":26.0,"Plan Rows":1000,"Plan Width":32,"Actual Startup Time":0.01,"Actual Total Time":0.4,"Actual Rows":1000,"Actual Loops":1}]}]}]}]}]},"Planning Time":0.9,"Execution Time":41.6}]"#;

fn explain(s: &mut App) {
    query(s);
    let tab = s.active_tab;
    if let Some(q) = s.query_mut(tab) {
        let raw = ExplainRaw {
            db_type: DatabaseType::PostgreSQL,
            sql: SHOWCASE.into(),
            rows: vec![vec!["QUERY PLAN".into()], vec![PLAN.into()]],
            analyzed: true,
            elapsed: Duration::from_millis(47),
        };
        q.plan = crate::query::explain::PlanState::for_raw(&raw);
        q.output = Output::Plan(Arc::new(raw));
    }
}

fn inspector(s: &mut App) {
    seed(s);
    let Some(conn) = s.active_conn else { return };
    crate::tabs::open_table(s, conn, entry("public", "orders", TableKind::Table));
}

fn settings(s: &mut App) {
    seed(s);
    crate::tabs::open_settings(s, Some(crate::settings::Page::Queries));
}

/// The window preferences, as with a tray icon on screen.
fn settings_general(s: &mut App) {
    seed(s);
    s.tray.stand_in = Some(Some(true));
    crate::tabs::open_settings(s, Some(crate::settings::Page::General));
}

/// The question the first close asks.
fn first_close(s: &mut App) {
    query(s);
    s.tray.stand_in = Some(Some(true));
    // A demo run has no window: nothing closes, the dialog only shows.
    s.question = Some(crate::lifecycle::first_close_dialog(s));
}

fn saved_queries(s: &mut App) {
    use dbcrust_gui_core::dbcrust_app::config::NamedQueryScope;
    seed(s);
    let queries = [
        (
            "monthly_revenue",
            "-- Revenue per month, last year\nselect date_trunc('month', placed_at) as month,\n       sum(total) as revenue\nfrom orders\nwhere placed_at > now() - interval '1 year'\ngroup by 1\norder by 1;",
            NamedQueryScope::DatabaseType(DatabaseType::PostgreSQL),
            Some("Revenue per calendar month, last 12 months"),
        ),
        (
            "customer_orders",
            "select * from orders where customer_id = $1 order by placed_at desc limit $2;",
            NamedQueryScope::Global,
            Some("A customer's latest orders"),
        ),
        (
            "table_sizes",
            "select relname, pg_size_pretty(pg_total_relation_size(oid))\nfrom pg_class where relkind = 'r' order by pg_total_relation_size(oid) desc;",
            NamedQueryScope::DatabaseType(DatabaseType::PostgreSQL),
            None,
        ),
        (
            "recent_events",
            "select * from events order by ts desc limit 50;",
            NamedQueryScope::DatabaseType(DatabaseType::SQLite),
            None,
        ),
        // A session scope is a long name: it must not crowd out the query's.
        (
            "is_django_migration_applied",
            "select applied from django_migrations where app = '$1' and name like '$2%';",
            NamedQueryScope::Session(
                "postgres://app@staging-db.internal.example.com/orders".into(),
            ),
            None,
        ),
    ];
    for (name, sql, scope, desc) in queries {
        let _ = s
            .store
            .update_named_query(None, name, sql, scope, desc.map(String::from));
    }
    crate::tabs::open_settings(s, Some(crate::settings::Page::SavedQueries));
    let key = s
        .store
        .all_named_queries()
        .iter()
        .find(|q| q.name == "monthly_revenue")
        .map(|q| q.key.clone());
    if let Some(key) = key {
        crate::settings::saved_queries::select(s, key);
    }
}

/// Saved queries as the screenshots of the report show them.
fn library(s: &mut App) {
    use dbcrust_gui_core::dbcrust_app::config::NamedQueryScope;
    let queries = [
        (
            "cancel_query",
            "select pg_cancel_backend($1);",
            "Cancel a backend by its pid",
        ),
        (
            "is_django_migration_applied",
            "select applied from django_migrations where app = '$1' and name like '$2%'",
            "Was this Django migration applied?",
        ),
        (
            "table_size",
            "select pg_size_pretty(pg_total_relation_size('$1'));",
            "Size of a table with its indexes",
        ),
    ];
    for (name, sql, desc) in queries {
        // A scene is made again in the same store: the query is there already
        let saved = s.store.update_named_query(
            None,
            name,
            sql,
            NamedQueryScope::Global,
            Some(desc.to_string()),
        );
        if let Err(error) = saved {
            eprintln!("scene: could not save {name}: {error}");
        }
    }
}

/// A call typed in the editor, the arguments' hint under the caret, and the
/// result of the saved query it ran.
fn saved_call(s: &mut App) {
    seed(s);
    library(s);
    let conn = s.active_conn;
    let text = r#"is_django_migration_applied "accounts_core" "001""#;
    let tab = crate::tabs::open_query(s, conn, Some("Migrations".into()), text.into());
    if let Some(q) = s.query_mut(tab) {
        q.editor.set_caret(text.len() - 1);
        q.editor.focused = true;
        let rs = Arc::new(ResultSet {
            columns: vec!["applied".into()],
            rows: vec![vec![Some("2026-03-18 09:41:07+00".into())]],
            elapsed: Duration::from_millis(3),
            auto_limit: None,
            cut_while_reading: false,
            sql: "select applied from django_migrations where app = 'accounts_core' and name like '001%'".into(),
        });
        q.grid.reset(&rs);
        q.ran = Some((q.editor.text.clone(), conn));
        q.output = Output::Results {
            outcomes: vec![Outcome::Rows(rs)],
            failure: None,
            shown: 0,
            total_elapsed: Duration::from_millis(3),
        };
    }
}

/// The completion list at the start of a statement with a saved query
/// highlighted, and its card beside the list.
fn saved_complete(s: &mut App) {
    seed(s);
    library(s);
    let conn = s.active_conn;
    let tab = crate::tabs::open_query(s, conn, Some("Migrations".into()), "is_d".into());
    if let Some(q) = s.query_mut(tab) {
        q.editor.set_caret(4);
        q.editor.focused = true;
    }
    crate::query::completion::open(s, tab);
}

/// A saved query opened to be changed: the tab says it is editing it.
fn saved_edit(s: &mut App) {
    seed(s);
    library(s);
    let key = s
        .store
        .all_named_queries()
        .iter()
        .find(|q| q.name == "table_size")
        .map(|q| q.key.clone());
    if let Some(key) = key {
        crate::settings::saved_queries::edit_saved_query(s, &key);
    }
}

fn palette(s: &mut App) {
    query(s);
    crate::palette::open(s, crate::palette::Mode::All);
    if let Some(p) = s.palette.as_mut() {
        p.query.replace_text("ord".to_string());
    }
}

/// Unlocking an existing `secrets.enc` file when connecting to a saved session.
fn secrets_unlock(s: &mut App) {
    home(s);
    let mut dialog = crate::secrets::SecretsDialog::new(
        crate::secrets::Mode::Unlock,
        "Enter your passphrase to read the saved password for “shop-prod”.",
        crate::secrets::PendingAction::Connect {
            kind: crate::home::attempts::AttemptKind::Connect,
            target: dbcrust_gui_core::launcher::session_key("shop-prod"),
            subject: "shop-prod".into(),
            request: dbcrust_gui_core::ConnectRequest::session("shop-prod"),
            identity: None,
            env: None,
        },
    );
    dialog.passphrase.replace_text("hunter2-wrong");
    dialog.error = Some("Wrong passphrase. Try again.".into());
    s.dialog = Some(crate::dialogs::Dialog::Secrets(Box::new(dialog)));
}

/// Creating a passphrase for a new `secrets.enc` file on first password save.
fn secrets_create(s: &mut App) {
    home_new(s);
    let dialog = crate::secrets::SecretsDialog::new(
        crate::secrets::Mode::Create,
        "Choose a passphrase to encrypt saved passwords on this computer. There is no recovery if you forget it.",
        crate::secrets::PendingAction::Connect {
            kind: crate::home::attempts::AttemptKind::Connect,
            target: "new".into(),
            subject: "analytics".into(),
            request: dbcrust_gui_core::ConnectRequest::url(
                "postgres://analyst@db.analytics.internal/warehouse",
            ),
            identity: None,
            env: None,
        },
    );
    s.dialog = Some(crate::dialogs::Dialog::Secrets(Box::new(dialog)));
}
