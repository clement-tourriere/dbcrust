//! Plan view model for the desktop app: thin adapter over
//! [`dbcrust_core::explain_plan`], adding desktop timing-strip labels.

use crate::types::ExplainRaw;
pub use dbcrust_core::explain_plan::{
    ESTIMATE_MISMATCH_FACTOR, NodeKind, PlanBody, PlanGrade, PlanModel, PlanNodeModel,
    PlanObservation, PlanSection, PlanSummary, PlanTree, Property, PropertyGroup, Severity,
    format_cost, format_count, format_ms,
};

/// Build a [`PlanModel`] from an [`ExplainRaw`] payload. Never fails:
/// unrecognised output falls back to text.
pub fn from_raw(raw: &ExplainRaw) -> PlanModel {
    PlanModel::from_rows(&raw.db_type, &raw.rows)
}

/// A timing shown in the plan header, named for what it really measures.
#[derive(Debug, Clone, PartialEq)]
pub struct TimingStat {
    pub label: &'static str,
    pub value: String,
    pub tooltip: &'static str,
}

impl TimingStat {
    fn new(label: &'static str, ms: f64, tooltip: &'static str) -> Self {
        Self {
            label,
            value: format_ms(ms),
            tooltip,
        }
    }
}

/// The timings of a plan, honestly labelled. `elapsed_ms` is how long the
/// request took end to end: without `ANALYZE` that is only the time to
/// collect the plan (the statement did not run); with it, the statement ran
/// and the engine's own execution figure, when it reports one, is what
/// counts.
pub fn timing_stats(analyzed: bool, elapsed_ms: f64, summary: &PlanSummary) -> Vec<TimingStat> {
    let mut stats = Vec::new();
    if analyzed {
        match summary.execution_ms {
            Some(execution) => {
                stats.push(TimingStat::new(
                    "Execution",
                    execution,
                    "Measured by the engine while it ran the statement (EXPLAIN ANALYZE)",
                ));
                if let Some(planning) = summary.planning_ms {
                    stats.push(TimingStat::new(
                        "Planning",
                        planning,
                        "Time the engine spent planning the statement",
                    ));
                }
                stats.push(TimingStat::new(
                    "Round trip",
                    elapsed_ms,
                    "Request to answer, including the connection and running the statement",
                ));
            }
            None => stats.push(TimingStat::new(
                "Ran and explained in",
                elapsed_ms,
                "The statement was executed to measure the plan; this is the whole request",
            )),
        }
    } else {
        stats.push(TimingStat::new(
            "Plan collected in",
            elapsed_ms,
            "Time to get this plan from the engine. The statement was not executed.",
        ));
        if let Some(planning) = summary.planning_ms {
            stats.push(TimingStat::new(
                "Planning",
                planning,
                "Time the engine spent planning the statement",
            ));
        }
    }
    stats
}

#[cfg(test)]
mod tests {
    use super::*;
    use dbcrust_core::database::DatabaseType;
    use std::time::Duration;

    fn raw(db_type: DatabaseType, rows: &[&[&str]], analyzed: bool) -> ExplainRaw {
        ExplainRaw {
            db_type,
            sql: "select 1".into(),
            rows: rows
                .iter()
                .map(|row| row.iter().map(|cell| (*cell).to_string()).collect())
                .collect(),
            analyzed,
            elapsed: Duration::from_millis(3),
        }
    }

    #[test]
    fn from_raw_delegates_to_shared_plan_model() {
        let sqlite = from_raw(&raw(
            DatabaseType::SQLite,
            &[
                &["id", "parent", "notused", "detail"],
                &["2", "0", "0", "SCAN customers"],
                &["5", "0", "0", "USE TEMP B-TREE FOR ORDER BY"],
            ],
            false,
        ));
        let tree = sqlite.tree().expect("sqlite tree");
        assert_eq!(tree.nodes.len(), 2);
        assert_eq!(sqlite.summary.full_scans, 1);
        assert_eq!(sqlite.summary.warning_count, 2);

        let datafusion = from_raw(&raw(
            DatabaseType::Parquet,
            &[
                &["plan_type", "plan"],
                &["logical_plan", "Projection: a\n  TableScan: t"],
            ],
            false,
        ));
        assert!(matches!(datafusion.body, PlanBody::Sections(ref s) if s.len() == 1));
    }

    #[test]
    fn plan_collection_time_is_not_called_execution_time() {
        let summary = PlanSummary::default();
        let stats = timing_stats(false, 0.43, &summary);
        assert_eq!(stats.len(), 1);
        assert_eq!(
            (stats[0].label, stats[0].value.as_str()),
            ("Plan collected in", "0.43 ms")
        );
        assert!(stats[0].tooltip.contains("not executed"));
    }

    #[test]
    fn analyzed_plans_report_the_engine_execution_time() {
        let plan = r#"[{"Plan":{"Node Type":"Seq Scan","Relation Name":"t","Startup Cost":0.0,"Total Cost":1.0,"Plan Rows":1,"Plan Width":4,"Actual Startup Time":0.1,"Actual Total Time":51.2,"Actual Rows":1,"Actual Loops":1},"Planning Time":0.4,"Execution Time":51.2}]"#;
        let model = from_raw(&raw(
            DatabaseType::PostgreSQL,
            &[&["QUERY PLAN"], &[plan]],
            true,
        ));
        let stats = timing_stats(true, 60.0, &model.summary);
        let labels: Vec<_> = stats.iter().map(|s| s.label).collect();
        assert_eq!(labels, vec!["Execution", "Planning", "Round trip"]);
        assert_eq!(stats[0].value, "51.2 ms");
        assert!(!labels.contains(&"Plan collected in"));
    }

    #[test]
    fn analyzed_without_engine_timings_names_the_whole_request() {
        let stats = timing_stats(true, 12.0, &PlanSummary::default());
        assert_eq!(stats.len(), 1);
        assert_eq!(stats[0].label, "Ran and explained in");
    }
}
