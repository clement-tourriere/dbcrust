//! The plan view: a summary strip, the plan as a tree with each operation's
//! share of the work, and the selected operation's details and the plan's
//! observations beside it. Engines without a tree plan show their output.

use crate::app::App;
use crate::icons;
use crate::widgets;
use dbcrust_gui_core::TabId;
use dbcrust_gui_core::explain::{self, NodeKind, PlanBody, PlanModel, PlanNodeModel, Severity};
use dbcrust_gui_core::types::ExplainRaw;
use rune::{Color, El, Icon, Key, KeyEvent, ScrollSpec, TextStyle, Tx, col, el, icon, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize, Kit, SegmentedControl};
use std::collections::HashSet;
use std::sync::Arc;

#[derive(Default)]
pub struct PlanState {
    pub model: Option<Arc<PlanModel>>,
    pub selected: Option<usize>,
    pub folded: HashSet<usize>,
    pub raw: bool,
}

impl PlanState {
    pub fn for_raw(raw: &ExplainRaw) -> PlanState {
        let model = PlanModel::from_raw(raw);
        let selected = model.tree().and_then(|t| t.hottest());
        PlanState {
            model: Some(Arc::new(model)),
            selected,
            folded: HashSet::new(),
            raw: false,
        }
    }
}

fn state(s: &mut App, tab: TabId) -> Option<&mut PlanState> {
    s.query_mut(tab).map(|q| &mut q.plan)
}

fn severity_color(k: &Kit, sev: Severity) -> Color {
    match sev {
        Severity::Critical => k.c.danger.icon,
        Severity::Warning => k.c.warning.icon,
        Severity::Good => k.c.success.icon,
        Severity::Neutral => k.c.icon_muted,
    }
}

fn kind_icon(kind: NodeKind) -> &'static Icon {
    match kind {
        NodeKind::Scan => &icons::TABLE,
        NodeKind::IndexScan => &icons::SEARCH,
        NodeKind::Join => &icons::LINK,
        NodeKind::Sort => &icons::ARROW_DOWN,
        NodeKind::Aggregate => &icons::SIGMA,
        NodeKind::Subquery => &icons::BRACES,
        NodeKind::Other => &icons::LAYERS,
    }
}

fn stat(k: &Kit, label: &str, value: String, help: Option<&str>, tone: Option<Color>) -> El {
    let c = &k.c;
    let mut e = col()
        .gap(1.0)
        .px(12.0)
        .child(
            text(label.to_string())
                .font(k.ty.text_xsmall_medium)
                .color(c.text_faint),
        )
        .child(
            text(value)
                .font(TextStyle {
                    size: 13.0,
                    line_height: 18.0,
                    ..k.ty.mono
                })
                .color(tone.unwrap_or(c.text_base)),
        );
    if let Some(h) = help {
        e = e.help(h.to_string());
    }
    e
}

pub fn view(s: &App, tab: TabId, raw: &Arc<ExplainRaw>, k: &Kit, _layer: &mut Vec<El>) -> El {
    let Some(q) = s.query(tab) else { return col() };
    let st = &q.plan;
    let Some(model) = &st.model else { return col() };
    let c = &k.c;
    let summary = &model.summary;

    let mut strip = row()
        .key("plan-summary")
        .w_full()
        .min_h(52.0)
        .px(8.0)
        .py(8.0)
        .center_y()
        .flex_wrap();
    if let Some(cost) = summary.total_cost {
        strip = strip.child(stat(
            k,
            "COST",
            explain::format_cost(cost),
            Some("Planner cost units of the whole plan"),
            None,
        ));
    }
    match (summary.actual_rows, summary.plan_rows) {
        (Some(a), Some(p)) => {
            strip = strip.child(stat(
                k,
                "ROWS",
                format!(
                    "{} (est. {})",
                    explain::format_count(a),
                    explain::format_count(p)
                ),
                None,
                None,
            ))
        }
        (Some(a), None) => {
            strip = strip.child(stat(k, "ROWS", explain::format_count(a), None, None))
        }
        (None, Some(p)) => {
            strip = strip.child(stat(
                k,
                "ROWS",
                format!("~{}", explain::format_count(p)),
                None,
                None,
            ))
        }
        _ => {}
    }
    if summary.node_count > 0 {
        strip = strip.child(stat(k, "NODES", summary.node_count.to_string(), None, None));
        let tone = if summary.warning_count > 0 {
            Some(c.warning.fg)
        } else {
            Some(c.success.fg)
        };
        let value = if summary.observation_count == 0 {
            "none".to_string()
        } else {
            summary.observation_count.to_string()
        };
        strip = strip.child(stat(k, "OBSERVATIONS", value, None, tone));
    }
    let elapsed_ms = raw.elapsed.as_secs_f64() * 1000.0;
    for t in explain::timing_stats(raw.analyzed, elapsed_ms, summary) {
        strip = strip.child(stat(
            k,
            &t.label.to_uppercase(),
            t.value.clone(),
            Some(t.tooltip),
            None,
        ));
    }
    if raw.db_type == dbcrust_gui_core::DatabaseType::PostgreSQL && !raw.analyzed {
        strip = strip.child(
            widgets::chip(k, "Estimates only · no timings", c.text_muted, c.layer_01).ml(8.0),
        );
    }
    strip = strip.child(el().grow(1.0));
    if model.tree().is_some() {
        strip = strip.child(
            SegmentedControl::new(&["Plan", "Raw"], Some(st.raw as usize))
                .label("Plan view")
                .fit()
                .on_pick(move |s: &mut App, i, _tx: &mut Tx| {
                    if let Some(p) = state(s, tab) {
                        p.raw = i == 1;
                    }
                })
                .build(k)
                .mr(8.0),
        );
    }
    let copy_text = model.raw.clone();
    let is_json = model.raw_is_json;
    strip = strip.child(
        Button::new("Copy plan")
            .variant(ButtonVariant::Outline)
            .control_size(ControlSize::Small)
            .icon(&icons::COPY)
            .help(if is_json {
                "The plan as JSON: it pastes into explain.dalibo.com"
            } else {
                "The plan as text"
            })
            .on_press(move |s: &mut App, tx: &mut Tx| {
                tx.copy(copy_text.clone());
                s.notices.copied(if is_json {
                    "Copied the plan JSON"
                } else {
                    "Copied the plan"
                });
            })
            .build(k),
    );

    let mut page = col().key("plan").w_full().grow(1.0).min_h(0.0).child(strip);
    if let Some(note) = &model.note {
        page = page.child(
            row()
                .px(16.0)
                .pb(8.0)
                .gap(6.0)
                .center_y()
                .child(icon(&icons::INFO, 13.0).color(c.icon_muted))
                .child(
                    text(note.clone())
                        .font(k.ty.text_small)
                        .color(c.text_muted)
                        .wrap(),
                ),
        );
    }
    page = page.child(widgets::rule(k));
    let body = match (&model.body, st.raw) {
        (PlanBody::Tree(tree), false) => tree_view(s, tab, st, tree, k),
        (PlanBody::Table { header, rows }, _) => table_view(header, rows, k),
        (PlanBody::Sections(sections), _) => {
            let mut col_ = col().w_full().padding(16.0).gap(16.0);
            for sec in sections {
                col_ = col_
                    .child(widgets::eyebrow(k, &sec.title, None))
                    .child(code_block(&sec.text, k));
            }
            col()
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .scroll(ScrollSpec {
                    stick_bottom: false,
                })
                .child(col_)
        }
        _ => col()
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .scroll(ScrollSpec {
                stick_bottom: false,
            })
            .child(col().padding(16.0).child(code_block(&model.raw, k))),
    };
    page.child(body)
}

fn code_block(t: &str, k: &Kit) -> El {
    text(t.to_string())
        .font(TextStyle {
            size: 12.5,
            line_height: 19.0,
            ..k.ty.mono
        })
        .color(k.c.text_base)
        .selectable(true)
        .selection_color(k.selection())
}

fn table_view(header: &[String], rows: &[Vec<String>], k: &Kit) -> El {
    let c = &k.c;
    let cell = |t: &str, head: bool| {
        text(t.to_string())
            .font(if head {
                k.ty.text_small_medium
            } else {
                TextStyle {
                    size: 12.0,
                    ..k.ty.mono
                }
            })
            .color(if head { c.text_muted } else { c.text_base })
            .w(180.0)
            .truncate()
            .help_when_truncated(t.to_string())
    };
    let mut table = col().w_full().padding(12.0).gap(6.0);
    table = table.child(
        row()
            .gap(8.0)
            .children(header.iter().map(|h| cell(h, true))),
    );
    for r in rows {
        table = table.child(row().gap(8.0).children(r.iter().map(|v| cell(v, false))));
    }
    col().w_full().grow(1.0).min_h(0.0).scroll_xy().child(table)
}

fn visible_nodes<'a>(
    tree: &'a explain::PlanTree,
    folded: &HashSet<usize>,
) -> Vec<&'a PlanNodeModel> {
    let mut out = Vec::new();
    let mut hidden_below: Option<usize> = None;
    for node in &tree.nodes {
        if let Some(depth) = hidden_below {
            if node.depth > depth {
                continue;
            }
            hidden_below = None;
        }
        out.push(node);
        if folded.contains(&node.index) && !node.children.is_empty() {
            hidden_below = Some(node.depth);
        }
    }
    out
}

fn tree_view(s: &App, tab: TabId, st: &PlanState, tree: &explain::PlanTree, k: &Kit) -> El {
    let c = &k.c;
    let timed = tree.has_actuals;
    let header = row()
        .w_full()
        .h(30.0)
        .px(16.0)
        .center_y()
        .fill(crate::theme::surfaces(k).chrome)
        .child(
            text("Operation")
                .font(k.ty.text_small_medium)
                .color(c.text_muted)
                .grow(1.0),
        )
        .child(
            text(if timed {
                "Share of time"
            } else {
                "Share of cost"
            })
            .font(k.ty.text_small_medium)
            .color(c.text_muted)
            .w(120.0),
        )
        .child(
            text(if timed { "Rows (est.)" } else { "Rows" })
                .font(k.ty.text_small_medium)
                .color(c.text_muted)
                .w(130.0)
                .align(rune::Align::End),
        )
        .child(
            text(if timed { "Time" } else { "Cost" })
                .font(k.ty.text_small_medium)
                .color(c.text_muted)
                .w(90.0)
                .align(rune::Align::End),
        );
    let mut list = col().key("plan-rows").w_full().pb(12.0);
    for node in visible_nodes(tree, &st.folded) {
        list = list.child(node_row(tab, st, node, timed, k));
    }
    let left = col()
        .key("plan-tree")
        .grow(1.0)
        .min_w(0.0)
        .h_full()
        .focusable(true)
        .on_key(move |s: &mut App, ev: &KeyEvent, _tx: &mut Tx| tree_key(s, tab, ev))
        .child(header)
        .child(
            col()
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .scroll(ScrollSpec {
                    stick_bottom: false,
                })
                .child(list),
        );
    row()
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .child(left)
        .child(el().w(1.0).h_full().fill(c.border_weak))
        .child(side_panel(s, tab, st, tree, k))
}

fn node_row(tab: TabId, st: &PlanState, node: &PlanNodeModel, timed: bool, k: &Kit) -> El {
    let c = &k.c;
    let i = node.index;
    let selected = st.selected == Some(i);
    let folded = st.folded.contains(&i);
    let indent = node.depth as f32 * 18.0;
    let chevron = if node.children.is_empty() {
        el().w(16.0)
    } else {
        row()
            .size(16.0, 16.0)
            .center()
            .cursor(rune::Cursor::Pointer)
            .child(
                icon(
                    if folded {
                        &icons::CHEVRON_RIGHT
                    } else {
                        &icons::CHEVRON_DOWN
                    },
                    12.0,
                )
                .color(c.icon_muted),
            )
            .on_press(move |s: &mut App| {
                if let Some(p) = state(s, tab) {
                    if !p.folded.remove(&i) {
                        p.folded.insert(i);
                    }
                }
            })
    };
    let mut label = row()
        .gap(6.0)
        .center_y()
        .min_w(0.0)
        .shrink()
        .child(icon(kind_icon(node.kind), 14.0).color(severity_color(k, node.severity)))
        .child(
            text(node.title.clone())
                .font(k.ty.text_small_medium)
                .color(c.text_base),
        );
    if let Some(rel) = &node.relation {
        label = label.child(
            text(rel.clone())
                .font(TextStyle {
                    size: 12.0,
                    ..k.ty.mono
                })
                .color(c.text_accent)
                .truncate(),
        );
    }
    if let Some(ix) = &node.index_name {
        label = label.child(
            text(format!("using {ix}"))
                .font(k.ty.text_small)
                .color(c.text_muted)
                .truncate(),
        );
    }
    if let Some(detail) = &node.detail {
        // Only the room the rest leaves: the relation never gives way to it.
        label = label.child(
            text(detail.clone())
                .font(k.ty.text_small)
                .color(c.text_faint)
                .truncate()
                .w(0.0)
                .grow(1.0)
                .min_w(0.0)
                .help_when_truncated(detail.clone()),
        );
    }
    let share = node.share.clamp(0.0, 1.0) as f32;
    let bar_color = if share >= 0.5 {
        c.danger.icon
    } else if share >= 0.25 {
        c.warning.icon
    } else {
        c.icon_muted
    };
    let pct = if share <= 0.0 {
        "—".to_string()
    } else if share < 0.01 {
        "<1%".into()
    } else {
        format!("{:.0}%", share * 100.0)
    };
    let share_cell = row()
        .w(120.0)
        .gap(8.0)
        .center_y()
        .child(
            row()
                .w(64.0)
                .h(6.0)
                .radius(3.0)
                .fill(c.layer_02)
                .child(el().w(64.0 * share).h_full().radius(3.0).fill(bar_color)),
        )
        .child(
            text(pct)
                .font(TextStyle {
                    size: 11.5,
                    ..k.ty.mono
                })
                .color(c.text_muted),
        );
    let rows_text = match (node.actual_rows, node.plan_rows) {
        (Some(a), Some(p)) => format!(
            "{} ×{} ({})",
            explain::format_count(a),
            node.actual_loops.unwrap_or(1),
            explain::format_count(p)
        ),
        (Some(a), None) => explain::format_count(a),
        (None, Some(p)) => explain::format_count(p),
        _ => "—".into(),
    };
    let off = node
        .estimate_factor
        .filter(|f| *f >= explain::ESTIMATE_MISMATCH_FACTOR);
    let mut rows_cell = row().w(130.0).gap(4.0).justify_end().center_y();
    if let Some(f) = off {
        rows_cell = rows_cell
            .child(icon(&icons::TRIANGLE_ALERT, 12.0).color(c.warning.icon))
            .help(format!("Estimate off by {f:.0}×"));
    }
    rows_cell = rows_cell.child(
        text(rows_text)
            .font(TextStyle {
                size: 12.0,
                ..k.ty.mono
            })
            .color(c.text_base),
    );
    let last = if timed {
        node.exclusive_time_ms
            .map(explain::format_ms)
            .unwrap_or_else(|| "—".into())
    } else {
        node.total_cost
            .map(explain::format_cost)
            .unwrap_or_else(|| "—".into())
    };
    row()
        .key(format!("node{i}"))
        .w_full()
        .h(30.0)
        .pl(8.0 + indent)
        .pr(16.0)
        .gap(4.0)
        .center_y()
        .fill(if selected {
            crate::theme::surfaces(k).selected
        } else {
            Color::TRANSPARENT
        })
        .hover(k.c.hover)
        .child(chevron)
        .child(label.grow(1.0))
        .child(share_cell)
        .child(rows_cell)
        .child(
            text(last)
                .font(TextStyle {
                    size: 12.0,
                    ..k.ty.mono
                })
                .color(c.text_muted)
                .w(90.0)
                .align(rune::Align::End),
        )
        .on_press(move |s: &mut App| {
            if let Some(p) = state(s, tab) {
                p.selected = Some(i);
            }
        })
}

fn side_panel(_s: &App, tab: TabId, st: &PlanState, tree: &explain::PlanTree, k: &Kit) -> El {
    let c = &k.c;
    let mut panel = col()
        .key("plan-side")
        .w(340.0)
        .h_full()
        .padding(16.0)
        .gap(14.0);
    match st.selected.and_then(|i| tree.nodes.get(i)) {
        Some(node) => {
            panel = panel
                .child(widgets::eyebrow(k, "Selected operation", None))
                .child(
                    text(node.label())
                        .font(k.ty.ui_medium)
                        .color(c.text_base)
                        .wrap(),
                );
            let mut rows: Vec<El> = Vec::new();
            let mut metric = |label: &str, value: Option<String>| {
                if let Some(v) = value {
                    rows.push(widgets::property(
                        k,
                        label,
                        text(v)
                            .font(TextStyle {
                                size: 12.0,
                                ..k.ty.mono
                            })
                            .color(c.text_base),
                    ));
                }
            };
            metric(
                "Share",
                (node.share > 0.0).then(|| format!("{:.1}%", node.share * 100.0)),
            );
            metric(
                "Cost",
                node.total_cost.map(|t| {
                    format!(
                        "{} → {}",
                        node.startup_cost
                            .map(explain::format_cost)
                            .unwrap_or_default(),
                        explain::format_cost(t)
                    )
                }),
            );
            metric("Own cost", node.exclusive_cost.map(explain::format_cost));
            metric(
                "Rows",
                node.actual_rows.map(explain::format_count).or_else(|| {
                    node.plan_rows
                        .map(|p| format!("~{}", explain::format_count(p)))
                }),
            );
            metric("Time / loop", node.actual_time_ms.map(explain::format_ms));
            metric("Own time", node.exclusive_time_ms.map(explain::format_ms));
            metric("Loops", node.actual_loops.map(|l| l.to_string()));
            panel = panel.child(col().gap(2.0).children(rows));
            for group in &node.properties {
                let mut g = col().gap(2.0).child(widgets::eyebrow(k, group.title, None));
                for p in &group.items {
                    let value = if p.code {
                        text(p.value.clone())
                            .font(TextStyle {
                                size: 12.0,
                                line_height: 17.0,
                                ..k.ty.mono
                            })
                            .color(c.text_base)
                            .wrap()
                            .selectable(true)
                    } else {
                        text(p.value.clone())
                            .font(k.ty.text_small)
                            .color(c.text_base)
                            .wrap()
                    };
                    g = g.child(widgets::property(k, &p.key, value));
                }
                panel = panel.child(g);
            }
        }
        None => {
            panel = panel
                .child(
                    text("Select an operation")
                        .font(k.ty.ui_medium)
                        .color(c.text_base),
                )
                .child(
                    text("Click a row to see its costs, row counts, conditions and buffers.")
                        .font(k.ty.text_small)
                        .color(c.text_muted)
                        .wrap(),
                );
        }
    }
    let observations = tree.observations();
    panel = panel.child(widgets::rule(k)).child(widgets::eyebrow(
        k,
        "Plan observations",
        Some(observations.len()),
    ));
    if observations.is_empty() {
        panel = panel.child(
            text("Nothing in this plan stands out.")
                .font(k.ty.text_small)
                .color(c.text_muted),
        );
    }
    for o in observations {
        let node = o.node;
        let mut card = col()
            .w_full()
            .padding(10.0)
            .gap(4.0)
            .radius(8.0)
            .fill(c.layer_01)
            .border(1.0, c.border_weak)
            .cursor(rune::Cursor::Pointer)
            .hover(c.hover)
            .child(
                row()
                    .gap(6.0)
                    .center_y()
                    .child(icon(&icons::TRIANGLE_ALERT, 12.0).color(severity_color(k, o.severity)))
                    .child(
                        text(o.label.clone())
                            .font(k.ty.text_small_medium)
                            .color(c.text_base)
                            .truncate(),
                    ),
            )
            .child(
                text(o.issue.clone())
                    .font(k.ty.text_small)
                    .color(c.text_muted)
                    .wrap(),
            );
        for a in &o.advice {
            card = card.child(
                text(format!("→ {a}"))
                    .font(k.ty.text_small)
                    .color(c.text_base)
                    .wrap(),
            );
        }
        panel = panel.child(card.on_press(move |s: &mut App| {
            if let Some(p) = state(s, tab) {
                p.selected = Some(node);
                p.folded.clear();
            }
        }));
    }
    col()
        .h_full()
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .child(panel)
}

fn tree_key(s: &mut App, tab: TabId, ev: &KeyEvent) -> bool {
    let Some(q) = s.query_mut(tab) else {
        return false;
    };
    let Some(model) = q.plan.model.clone() else {
        return false;
    };
    let Some(tree) = model.tree() else {
        return false;
    };
    let visible: Vec<usize> = visible_nodes(tree, &q.plan.folded)
        .iter()
        .map(|n| n.index)
        .collect();
    let at = q
        .plan
        .selected
        .and_then(|sel| visible.iter().position(|i| *i == sel));
    let p = &mut q.plan;
    match ev.key {
        Key::Down => {
            p.selected = visible
                .get(at.map_or(0, |a| (a + 1).min(visible.len() - 1)))
                .copied()
        }
        Key::Up => p.selected = visible.get(at.map_or(0, |a| a.saturating_sub(1))).copied(),
        Key::Home => p.selected = visible.first().copied(),
        Key::End => p.selected = visible.last().copied(),
        Key::Left => {
            if let Some(sel) = p.selected {
                let node = &tree.nodes[sel];
                if !node.children.is_empty() && !p.folded.contains(&sel) {
                    p.folded.insert(sel);
                } else if let Some(parent) = node.parent {
                    p.selected = Some(parent);
                }
            }
        }
        Key::Right => {
            if let Some(sel) = p.selected {
                if !p.folded.remove(&sel) {
                    p.selected = tree.nodes[sel].children.first().copied().or(Some(sel));
                }
            }
        }
        _ => return false,
    }
    true
}
