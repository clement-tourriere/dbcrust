//! Performance analyzer for database query plans
//! Provides standardized performance analysis across PostgreSQL, MySQL, and SQLite
use crate::explain_plan::{
    NodeKind, PlanNodeModel, Severity, classify_sqlite_detail, parse_mysql_json_plan,
    parse_sqlite_plan_rows,
};
use nu_ansi_term::Color;
use serde_json::Value as JsonValue;

/// Performance levels for color coding
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PerformanceLevel {
    Excellent, // Green
    Good,      // Light Green
    Warning,   // Yellow
    Poor,      // Orange
    Critical,  // Red
}

impl PerformanceLevel {
    /// Get the color for this performance level
    pub fn color(&self) -> Color {
        match self {
            PerformanceLevel::Excellent => Color::Green,
            PerformanceLevel::Good => Color::LightGreen,
            PerformanceLevel::Warning => Color::Yellow,
            PerformanceLevel::Poor => Color::LightRed,
            PerformanceLevel::Critical => Color::Red,
        }
    }

    /// Get the emoji indicator for this performance level
    pub fn emoji(&self) -> &'static str {
        match self {
            PerformanceLevel::Excellent => "🟢",
            PerformanceLevel::Good => "🟢",
            PerformanceLevel::Warning => "🟡",
            PerformanceLevel::Poor => "🟠",
            PerformanceLevel::Critical => "🔴",
        }
    }

    /// Get the text description for this performance level
    pub fn description(&self) -> &'static str {
        match self {
            PerformanceLevel::Excellent => "EXCELLENT",
            PerformanceLevel::Good => "GOOD",
            PerformanceLevel::Warning => "WARNING",
            PerformanceLevel::Poor => "POOR",
            PerformanceLevel::Critical => "CRITICAL",
        }
    }
}

/// Performance metrics for a query operation
#[derive(Debug, Clone)]
pub struct PerformanceMetrics {
    pub operation_type: String,
    pub performance_level: PerformanceLevel,
    pub cost_score: f64,
    pub time_ms: Option<f64>,
    pub rows_examined: Option<u64>,
    pub rows_returned: Option<u64>,
    pub efficiency_percent: Option<f64>,
    pub recommendations: Vec<String>,
    pub warnings: Vec<String>,

    // Enhanced context information
    pub table_name: Option<String>,
    pub index_name: Option<String>,
    pub columns_used: Vec<String>,
    pub filter_conditions: Vec<String>,
    pub join_conditions: Vec<String>,
    pub sql_fragment: Option<String>,
    pub estimated_rows: Option<u64>,
    pub actual_loops: Option<u64>,
}

impl PerformanceMetrics {
    pub fn new(operation_type: String) -> Self {
        Self {
            operation_type,
            performance_level: PerformanceLevel::Good,
            cost_score: 0.0,
            time_ms: None,
            rows_examined: None,
            rows_returned: None,
            efficiency_percent: None,
            recommendations: Vec::new(),
            warnings: Vec::new(),
            table_name: None,
            index_name: None,
            columns_used: Vec::new(),
            filter_conditions: Vec::new(),
            join_conditions: Vec::new(),
            sql_fragment: None,
            estimated_rows: None,
            actual_loops: None,
        }
    }

    /// Calculate efficiency percentage from rows examined vs returned
    pub fn calculate_efficiency(&mut self) {
        if let (Some(examined), Some(returned)) = (self.rows_examined, self.rows_returned) {
            if examined > 0 {
                self.efficiency_percent = Some((returned as f64 / examined as f64) * 100.0);
            }
        }
    }

    /// Add a performance recommendation
    pub fn add_recommendation(&mut self, recommendation: String) {
        self.recommendations.push(recommendation);
    }

    /// Add a performance warning
    pub fn add_warning(&mut self, warning: String) {
        self.warnings.push(warning);
    }

    /// Add contextual information about columns used in the operation
    pub fn add_column(&mut self, column: String) {
        if !self.columns_used.contains(&column) {
            self.columns_used.push(column);
        }
    }

    /// Add filter condition for this operation
    pub fn add_filter_condition(&mut self, condition: String) {
        self.filter_conditions.push(condition);
    }

    /// Add join condition for this operation
    pub fn add_join_condition(&mut self, condition: String) {
        self.join_conditions.push(condition);
    }

    /// Generate specific index recommendation with DDL statement
    pub fn generate_index_recommendation(&self) -> Option<String> {
        if let Some(table) = &self.table_name {
            if !self.columns_used.is_empty() {
                let columns = self.columns_used.join(", ");
                return Some(format!(
                    "CREATE INDEX idx_{}_{} ON {} ({});",
                    table,
                    self.columns_used.join("_"),
                    table,
                    columns
                ));
            }
        }
        None
    }
}

/// Performance analyzer for different database types
pub struct PerformanceAnalyzer;

impl PerformanceAnalyzer {
    /// Analyze PostgreSQL EXPLAIN JSON output
    pub fn analyze_postgresql_plan(plan_json: &JsonValue) -> Vec<PerformanceMetrics> {
        let mut metrics = Vec::new();

        if let JsonValue::Array(plans) = plan_json {
            if let Some(plan) = plans.first() {
                if let Some(plan_obj) = plan.as_object() {
                    if let Some(plan_node) = plan_obj.get("Plan") {
                        Self::analyze_postgresql_node(plan_node, &mut metrics);
                    }
                }
            }
        }

        metrics
    }

    /// Recursively analyze PostgreSQL plan nodes
    fn analyze_postgresql_node(node: &JsonValue, metrics: &mut Vec<PerformanceMetrics>) {
        if let Some(node_obj) = node.as_object() {
            let mut metric = PerformanceMetrics::new(
                node_obj
                    .get("Node Type")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Unknown")
                    .to_string(),
            );

            // Extract timing information
            if let Some(JsonValue::Number(actual_time)) = node_obj.get("Actual Total Time") {
                metric.time_ms = actual_time.as_f64();
            }

            // Extract cost information
            if let Some(JsonValue::Number(total_cost)) = node_obj.get("Total Cost") {
                metric.cost_score = total_cost.as_f64().unwrap_or(0.0);
            }

            // Extract row information
            if let Some(JsonValue::Number(rows)) = node_obj.get("Actual Rows") {
                metric.rows_returned = rows.as_u64();
            }

            if let Some(JsonValue::Number(plan_rows)) = node_obj.get("Plan Rows") {
                metric.estimated_rows = plan_rows.as_u64();
            }

            if let Some(JsonValue::Number(loops)) = node_obj.get("Actual Loops") {
                metric.actual_loops = loops.as_u64();
            }

            // Extract contextual information
            Self::extract_postgresql_context(&mut metric, node_obj);

            // Calculate performance level based on operation type and metrics
            metric.performance_level =
                Self::calculate_postgresql_performance_level(&metric, node_obj);

            // Add recommendations based on operation type
            Self::add_postgresql_recommendations(&mut metric, node_obj);

            metrics.push(metric);

            // Recursively analyze child plans
            if let Some(JsonValue::Array(plans)) = node_obj.get("Plans") {
                for plan in plans {
                    Self::analyze_postgresql_node(plan, metrics);
                }
            }
        }
    }

    /// Extract contextual information from PostgreSQL plan node
    fn extract_postgresql_context(
        metric: &mut PerformanceMetrics,
        node_obj: &serde_json::Map<String, JsonValue>,
    ) {
        // Extract table/relation name
        if let Some(JsonValue::String(relation)) = node_obj.get("Relation Name") {
            metric.table_name = Some(relation.clone());
        }

        // Extract schema-qualified relation name if available
        if let Some(JsonValue::String(schema)) = node_obj.get("Schema") {
            if let Some(table) = &metric.table_name {
                metric.table_name = Some(format!("{schema}.{table}"));
            }
        }

        // Extract index name
        if let Some(JsonValue::String(index)) = node_obj.get("Index Name") {
            metric.index_name = Some(index.clone());
        }

        // Extract filter conditions
        if let Some(JsonValue::String(filter)) = node_obj.get("Filter") {
            metric.add_filter_condition(filter.clone());
        }

        // Extract index conditions
        if let Some(JsonValue::String(index_cond)) = node_obj.get("Index Cond") {
            metric.add_filter_condition(format!("Index condition: {index_cond}"));
            // Parse column names from index condition
            Self::extract_columns_from_condition(index_cond, &mut metric.columns_used);
        }

        // Extract recheck conditions
        if let Some(JsonValue::String(recheck_cond)) = node_obj.get("Recheck Cond") {
            metric.add_filter_condition(format!("Recheck condition: {recheck_cond}"));
            Self::extract_columns_from_condition(recheck_cond, &mut metric.columns_used);
        }

        // Extract join filter
        if let Some(JsonValue::String(join_filter)) = node_obj.get("Join Filter") {
            metric.add_join_condition(join_filter.clone());
            Self::extract_columns_from_condition(join_filter, &mut metric.columns_used);
        }

        // Extract hash condition for hash joins
        if let Some(JsonValue::String(hash_cond)) = node_obj.get("Hash Cond") {
            metric.add_join_condition(format!("Hash condition: {hash_cond}"));
            Self::extract_columns_from_condition(hash_cond, &mut metric.columns_used);
        }

        // Extract merge condition for merge joins
        if let Some(JsonValue::String(merge_cond)) = node_obj.get("Merge Cond") {
            metric.add_join_condition(format!("Merge condition: {merge_cond}"));
            Self::extract_columns_from_condition(merge_cond, &mut metric.columns_used);
        }

        // Extract sort keys
        if let Some(JsonValue::Array(sort_keys)) = node_obj.get("Sort Key") {
            for key in sort_keys {
                if let JsonValue::String(key_str) = key {
                    metric.add_column(key_str.clone());
                }
            }
        }

        // Extract group keys
        if let Some(JsonValue::Array(group_keys)) = node_obj.get("Group Key") {
            for key in group_keys {
                if let JsonValue::String(key_str) = key {
                    metric.add_column(key_str.clone());
                }
            }
        }

        // Extract output columns
        if let Some(JsonValue::Array(output)) = node_obj.get("Output") {
            for col in output {
                if let JsonValue::String(col_str) = col {
                    // Only add simple column references, not complex expressions
                    if !col_str.contains('(') && !col_str.contains('*') {
                        metric.add_column(col_str.clone());
                    }
                }
            }
        }

        // Generate SQL fragment for context
        match metric.operation_type.as_str() {
            "Seq Scan" | "Index Scan" | "Index Only Scan" | "Bitmap Heap Scan" => {
                if let Some(table) = &metric.table_name {
                    if let Some(index) = &metric.index_name {
                        metric.sql_fragment = Some(format!("Scanning {table} using {index}"));
                    } else {
                        metric.sql_fragment = Some(format!("Scanning {table}"));
                    }
                }
            }
            "Hash Join" | "Nested Loop" | "Merge Join" => {
                if !metric.join_conditions.is_empty() {
                    metric.sql_fragment =
                        Some(format!("Joining on: {}", metric.join_conditions.join(", ")));
                }
            }
            "Sort" => {
                if !metric.columns_used.is_empty() {
                    metric.sql_fragment =
                        Some(format!("Sorting by: {}", metric.columns_used.join(", ")));
                }
            }
            "Aggregate" => {
                if !metric.columns_used.is_empty() {
                    metric.sql_fragment = Some(format!(
                        "Aggregating on: {}",
                        metric.columns_used.join(", ")
                    ));
                }
            }
            "Gather Merge" => {
                metric.sql_fragment =
                    Some("Parallel query coordination and result merging".to_string());
            }
            "Subquery Scan" => {
                if let Some(table) = &metric.table_name {
                    metric.sql_fragment = Some(format!("Processing subquery result: {table}"));
                } else {
                    metric.sql_fragment = Some("Processing subquery result".to_string());
                }
            }
            _ => {}
        }
    }

    /// Extract column names from SQL conditions using simple pattern matching
    fn extract_columns_from_condition(condition: &str, columns: &mut Vec<String>) {
        // Simple regex-like pattern matching for column names
        // Look for patterns like "table.column" or standalone column names before operators
        let words: Vec<&str> = condition.split_whitespace().collect();

        for (i, word) in words.iter().enumerate() {
            // Skip operators and common SQL keywords
            if matches!(
                word.to_lowercase().as_str(),
                "and"
                    | "or"
                    | "not"
                    | "in"
                    | "like"
                    | "between"
                    | "is"
                    | "null"
                    | "="
                    | "!="
                    | "<"
                    | ">"
                    | "<="
                    | ">="
                    | "~~"
                    | "!~~"
            ) {
                continue;
            }

            // Check if next word is an operator (indicating this might be a column)
            if i + 1 < words.len() {
                let next_word = words[i + 1];
                if matches!(
                    next_word,
                    "=" | "!=" | "<" | ">" | "<=" | ">=" | "~~" | "!~~" | "IS" | "LIKE" | "ILIKE"
                ) {
                    let column = word.trim_matches(['(', ')', ',', '\'']).to_string();
                    if !column.is_empty() && !columns.contains(&column) {
                        columns.push(column);
                    }
                }
            }

            // Handle dot-notation (table.column)
            if word.contains('.') && !word.starts_with('$') {
                let parts: Vec<&str> = word.split('.').collect();
                if parts.len() == 2 {
                    let column = parts[1].trim_matches(['(', ')', ',', '\'']).to_string();
                    if !column.is_empty() && !columns.contains(&column) {
                        columns.push(column);
                    }
                }
            }
        }
    }

    /// Calculate performance level for PostgreSQL operations
    fn calculate_postgresql_performance_level(
        metric: &PerformanceMetrics,
        node_obj: &serde_json::Map<String, JsonValue>,
    ) -> PerformanceLevel {
        // Check for slow operations
        if metric.operation_type.contains("Seq Scan") {
            return PerformanceLevel::Warning;
        }

        // Check execution time thresholds
        if let Some(time) = metric.time_ms {
            if time > 1000.0 {
                return PerformanceLevel::Critical;
            } else if time > 100.0 {
                return PerformanceLevel::Warning;
            }
        }

        // Check cost thresholds
        if metric.cost_score > 10000.0 {
            return PerformanceLevel::Critical;
        } else if metric.cost_score > 1000.0 {
            return PerformanceLevel::Warning;
        }

        // Check row estimation accuracy
        if let (Some(JsonValue::Number(plan_rows)), Some(JsonValue::Number(actual_rows))) =
            (node_obj.get("Plan Rows"), node_obj.get("Actual Rows"))
        {
            if let (Some(plan), Some(actual)) = (plan_rows.as_f64(), actual_rows.as_f64()) {
                if actual > 0.0 {
                    let ratio = plan / actual;
                    if !(0.1..=10.0).contains(&ratio) {
                        return PerformanceLevel::Poor;
                    }
                }
            }
        }

        PerformanceLevel::Good
    }

    /// Add PostgreSQL-specific recommendations
    fn add_postgresql_recommendations(
        metric: &mut PerformanceMetrics,
        node_obj: &serde_json::Map<String, JsonValue>,
    ) {
        match metric.operation_type.as_str() {
            "Seq Scan" => {
                metric.add_warning("Full table scan detected".to_string());
                if let Some(table) = &metric.table_name {
                    if !metric.columns_used.is_empty() {
                        let columns = metric.columns_used.join(", ");
                        metric.add_recommendation(format!(
                            "Consider adding index: CREATE INDEX idx_{}_{} ON {} ({});",
                            table.replace('.', "_"),
                            metric.columns_used.join("_"),
                            table,
                            columns
                        ));
                    } else {
                        metric.add_recommendation(format!(
                            "Consider adding an index on table '{table}'"
                        ));
                    }
                }

                // Add filter-specific recommendations
                if !metric.filter_conditions.is_empty() {
                    metric.add_recommendation(
                        "Focus index on WHERE clause columns for better selectivity".to_string(),
                    );
                }
            }
            "Index Scan" | "Index Only Scan" => {
                if let Some(index) = &metric.index_name {
                    metric.sql_fragment = Some(format!("Uses index: {index}"));
                }

                // Check for index scan efficiency
                if let (Some(est), Some(actual)) = (metric.estimated_rows, metric.rows_returned) {
                    let ratio = if actual > 0 {
                        est as f64 / actual as f64
                    } else {
                        1.0
                    };
                    if ratio > 10.0 {
                        metric.add_warning("Poor cardinality estimate for index scan".to_string());
                        metric.add_recommendation(
                            "Consider running ANALYZE to update table statistics".to_string(),
                        );
                    }
                }
            }
            "Bitmap Heap Scan" => {
                metric.add_recommendation(
                    "Bitmap scan indicates moderate selectivity - consider composite index"
                        .to_string(),
                );
                if !metric.columns_used.is_empty() && metric.table_name.is_some() {
                    let columns = metric.columns_used.join(", ");
                    metric.add_recommendation(format!(
                        "Composite index suggestion: CREATE INDEX ON {} ({});",
                        metric.table_name.as_ref().unwrap(),
                        columns
                    ));
                }
            }
            "Nested Loop" => {
                if let Some(time) = metric.time_ms {
                    if time > 100.0 {
                        metric.add_recommendation(
                            "Consider using a hash join instead of nested loop".to_string(),
                        );
                        metric.add_recommendation(
                            "Ensure join columns are indexed on both tables".to_string(),
                        );
                    }
                }

                if !metric.join_conditions.is_empty() {
                    metric.add_recommendation(
                        "Ensure join columns have matching data types and are indexed".to_string(),
                    );
                }
            }
            "Hash Join" => {
                if !metric.join_conditions.is_empty() {
                    metric.sql_fragment = Some(format!(
                        "Hash join on: {}",
                        metric.join_conditions.join(", ")
                    ));
                }
            }
            "Merge Join" => {
                if !metric.join_conditions.is_empty() {
                    metric.sql_fragment = Some(format!(
                        "Merge join on: {}",
                        metric.join_conditions.join(", ")
                    ));
                    metric.add_recommendation(
                        "Merge join is efficient when both inputs are pre-sorted".to_string(),
                    );
                }
            }
            "Sort" => {
                if let Some(JsonValue::String(sort_method)) = node_obj.get("Sort Method") {
                    if sort_method.contains("external") {
                        metric.add_warning("Sort spilled to disk".to_string());
                        metric.add_recommendation(
                            "Consider increasing work_mem parameter".to_string(),
                        );
                        if let Some(table) = &metric.table_name {
                            if !metric.columns_used.is_empty() {
                                let columns = metric.columns_used.join(", ");
                                metric.add_recommendation(format!(
                                    "Or add index to avoid sorting: CREATE INDEX ON {table} ({columns});"
                                ));
                            }
                        }
                    } else {
                        metric.sql_fragment =
                            Some(format!("Sorting by: {}", metric.columns_used.join(", ")));
                    }
                }
            }
            "Aggregate" => {
                if !metric.columns_used.is_empty() {
                    metric.sql_fragment = Some(format!(
                        "Aggregating on: {}",
                        metric.columns_used.join(", ")
                    ));
                    if let Some(table) = &metric.table_name {
                        metric.add_recommendation(format!(
                            "Consider index on GROUP BY columns: CREATE INDEX ON {} ({});",
                            table,
                            metric.columns_used.join(", ")
                        ));
                    }
                }
            }
            "Gather Merge" => {
                metric.add_recommendation(
                    "Parallel processing - ensure max_parallel_workers_per_gather is appropriate"
                        .to_string(),
                );
                if let Some(time) = metric.time_ms {
                    if time > 50.0 {
                        metric.add_recommendation(
                            "Consider if parallel processing overhead is worth it for this query"
                                .to_string(),
                        );
                    }
                }
            }
            "Subquery Scan" => {
                metric.add_recommendation(
                    "Consider if subquery can be eliminated or rewritten as a JOIN".to_string(),
                );
                if let Some(time) = metric.time_ms {
                    if time > 20.0 {
                        metric.add_recommendation(
                            "Subquery processing is slow - review subquery logic".to_string(),
                        );
                    }
                }
            }
            _ => {}
        }

        // General cardinality estimate warnings
        if let (Some(estimated), Some(actual)) = (metric.estimated_rows, metric.rows_returned) {
            if estimated > 0 && actual > 0 {
                let ratio = estimated as f64 / actual as f64;
                if !(0.01..=100.0).contains(&ratio) {
                    metric.add_warning(format!(
                        "Poor row estimate: expected {}, got {} ({}x off)",
                        estimated,
                        actual,
                        ratio.max(1.0 / ratio) as u64
                    ));
                    metric.add_recommendation(
                        "Run ANALYZE on involved tables to update statistics".to_string(),
                    );
                }
            }
        }
    }

    /// Analyze MySQL EXPLAIN JSON output using the shared [`crate::explain_plan`] parser.
    pub fn analyze_mysql_plan(plan_json: &JsonValue) -> Vec<PerformanceMetrics> {
        let Some(model) = parse_mysql_json_plan(plan_json) else {
            return Vec::new();
        };
        let Some(tree) = model.tree() else {
            return Vec::new();
        };

        let mut metrics = Vec::new();
        for node in &tree.nodes {
            // Skip pure structural wrappers (e.g. a plain Nested loop join)
            // that carry neither a table relation nor findings.
            if node.relation.is_none()
                && node.warnings.is_empty()
                && node.recommendations.is_empty()
                && node.severity < Severity::Warning
            {
                continue;
            }
            metrics.push(Self::mysql_node_to_metrics(node));
        }

        metrics
    }

    fn mysql_node_to_metrics(node: &PlanNodeModel) -> PerformanceMetrics {
        let mut metric = PerformanceMetrics::new(node.title.clone());
        metric.table_name = node.relation.clone();
        metric.index_name = node.index_name.clone();
        metric.sql_fragment = node.detail.clone();
        metric.cost_score = node.exclusive_cost.or(node.total_cost).unwrap_or(0.0);
        metric.rows_examined = node.plan_rows;

        if let Some(produced) = node
            .properties
            .iter()
            .find(|group| group.title == "Access")
            .and_then(|group| {
                group
                    .items
                    .iter()
                    .find(|prop| prop.key == "rows_produced_per_join")
            })
            .and_then(|prop| prop.value.trim().parse::<u64>().ok())
        {
            metric.rows_returned = Some(produced);
        }
        metric.calculate_efficiency();

        metric.performance_level = Self::mysql_node_performance_level(node);
        metric.warnings = node.warnings.clone();
        metric.recommendations = node.recommendations.clone();

        if node.title == "Full index scan" && metric.warnings.is_empty() {
            metric.add_warning("Full index scan detected".to_string());
            metric.add_recommendation("Consider adding a more selective index".to_string());
        }

        if let Some(efficiency) = metric.efficiency_percent
            && efficiency < 10.0
            && !metric
                .warnings
                .iter()
                .any(|w| w.contains("survive the filter"))
        {
            metric.add_warning(format!("Poor filtering efficiency: {efficiency:.1}%"));
            metric
                .add_recommendation("Consider adding more selective WHERE conditions".to_string());
        }

        metric
    }

    fn mysql_node_performance_level(node: &PlanNodeModel) -> PerformanceLevel {
        match (node.title.as_str(), node.kind, node.severity) {
            ("Full table scan", _, _) => PerformanceLevel::Critical,
            ("Unique key lookup" | "Constant row", _, _) => PerformanceLevel::Excellent,
            (_, _, Severity::Critical) => PerformanceLevel::Critical,
            (_, _, Severity::Warning) => PerformanceLevel::Warning,
            _ => PerformanceLevel::Good,
        }
    }

    /// Calculate performance level for a MySQL access type via the shared classifier.
    #[cfg(test)]
    fn calculate_mysql_performance_level(
        _metric: &PerformanceMetrics,
        access_type: &str,
    ) -> PerformanceLevel {
        let node = crate::explain_plan::classify_mysql_access(access_type, None, None, None);
        Self::mysql_node_performance_level(&node)
    }

    /// Analyze SQLite EXPLAIN QUERY PLAN output using the shared [`crate::explain_plan`] parser.
    pub fn analyze_sqlite_plan(plan_rows: &[Vec<String>]) -> Vec<PerformanceMetrics> {
        // Skip header row if present
        let data_rows = if plan_rows.len() > 1
            && plan_rows[0].iter().any(|col| {
                col.to_lowercase().contains("id") || col.to_lowercase().contains("detail")
            }) {
            &plan_rows[1..]
        } else {
            plan_rows
        };

        if let Some(tree) = parse_sqlite_plan_rows(data_rows) {
            return tree
                .nodes
                .iter()
                .map(Self::sqlite_node_to_metrics)
                .collect();
        }

        data_rows
            .iter()
            .filter_map(|row| row.get(3).or_else(|| row.last()))
            .map(|detail| {
                let node = classify_sqlite_detail(detail);
                Self::sqlite_node_to_metrics(&node)
            })
            .collect()
    }

    fn sqlite_node_to_metrics(node: &PlanNodeModel) -> PerformanceMetrics {
        let mut metric = PerformanceMetrics::new(node.title.clone());
        metric.table_name = node.relation.clone();
        metric.index_name = node.index_name.clone();
        metric.sql_fragment = node.detail.clone();
        metric.performance_level = Self::sqlite_node_performance_level(node);
        metric.warnings = node.warnings.clone();
        metric.recommendations = node.recommendations.clone();
        metric
    }

    fn sqlite_node_performance_level(node: &PlanNodeModel) -> PerformanceLevel {
        match (node.title.as_str(), node.kind, node.severity) {
            (_, NodeKind::Scan, Severity::Warning | Severity::Critical) => {
                PerformanceLevel::Critical
            }
            ("Covering index search" | "Primary key lookup" | "Covering index scan", _, _) => {
                PerformanceLevel::Excellent
            }
            (_, _, Severity::Critical) => PerformanceLevel::Critical,
            (_, _, Severity::Warning) => PerformanceLevel::Warning,
            _ => PerformanceLevel::Good,
        }
    }

    /// Calculate performance level for SQLite operations via the shared classifier.
    #[cfg(test)]
    fn calculate_sqlite_performance_level(detail: &str) -> PerformanceLevel {
        let node = classify_sqlite_detail(detail);
        Self::sqlite_node_performance_level(&node)
    }

    /// Calculate overall performance score (0-100)
    pub fn calculate_overall_score(metrics: &[PerformanceMetrics]) -> u8 {
        if metrics.is_empty() {
            return 100;
        }

        let mut total_score = 0;
        for metric in metrics {
            let score = match metric.performance_level {
                PerformanceLevel::Excellent => 100,
                PerformanceLevel::Good => 80,
                PerformanceLevel::Warning => 60,
                PerformanceLevel::Poor => 40,
                PerformanceLevel::Critical => 20,
            };
            total_score += score;
        }

        (total_score / metrics.len()) as u8
    }

    /// Format performance metrics with colors and enhanced dashboard
    pub fn format_metrics_with_colors(metrics: &[PerformanceMetrics]) -> Vec<String> {
        let mut formatted = Vec::new();
        let overall_score = Self::calculate_overall_score(metrics);

        // Add header with overall score
        let score_color = if overall_score >= 80 {
            Color::Green
        } else if overall_score >= 60 {
            Color::Yellow
        } else {
            Color::Red
        };

        formatted.push(format!(
            "📊 {}",
            score_color.bold().paint(format!(
                "Query Performance Analysis (Score: {overall_score}/100)"
            ))
        ));

        // Add performance dashboard summary
        let dashboard_summary = Self::generate_performance_dashboard(metrics, overall_score);
        for line in dashboard_summary {
            formatted.push(line);
        }

        formatted.push(String::new());
        formatted.push(format!(
            "🔍 {}",
            Color::White.bold().paint("Detailed Operation Analysis:")
        ));
        formatted.push(String::new());

        // Add individual metrics
        for (i, metric) in metrics.iter().enumerate() {
            let color = metric.performance_level.color();
            let emoji = metric.performance_level.emoji();

            formatted.push(format!(
                "{} {} {} (Step {})",
                emoji,
                color.bold().paint(&metric.operation_type),
                color.paint(metric.performance_level.description()),
                i + 1
            ));

            // Add contextual information
            if let Some(table) = &metric.table_name {
                formatted.push(format!("  🏷️  Table: {}", Color::Blue.paint(table)));
            }

            if let Some(index) = &metric.index_name {
                formatted.push(format!("  🔍 Index: {}", Color::Green.paint(index)));
            }

            if !metric.columns_used.is_empty() {
                formatted.push(format!(
                    "  📋 Columns: {}",
                    Color::Purple.paint(metric.columns_used.join(", "))
                ));
            }

            if let Some(sql_fragment) = &metric.sql_fragment {
                formatted.push(format!(
                    "  📝 Context: {}",
                    Color::DarkGray.paint(sql_fragment)
                ));
            }

            // Add timing information if available
            if let Some(time) = metric.time_ms {
                let time_color = if time > 1000.0 {
                    Color::Red
                } else if time > 100.0 {
                    Color::Yellow
                } else {
                    Color::Green
                };
                formatted.push(format!(
                    "  ⏱️  Duration: {}",
                    time_color.paint(format!("{time:.2} ms"))
                ));
            }

            // Add cost information
            if metric.cost_score > 0.0 {
                let cost_color = if metric.cost_score > 10000.0 {
                    Color::Red
                } else if metric.cost_score > 1000.0 {
                    Color::Yellow
                } else {
                    Color::Green
                };
                formatted.push(format!(
                    "  💰 Cost: {}",
                    cost_color.paint(format!("{:.0}", metric.cost_score))
                ));
            }

            // Add row information with estimates vs actuals
            if let (Some(estimated), Some(actual)) = (metric.estimated_rows, metric.rows_returned) {
                let accuracy = if estimated > 0 {
                    let ratio = actual as f64 / estimated as f64;
                    if ratio > 0.8 && ratio < 1.2 {
                        ("✅", Color::Green)
                    } else if ratio > 0.5 && ratio < 2.0 {
                        ("⚠️", Color::Yellow)
                    } else {
                        ("❌", Color::Red)
                    }
                } else {
                    ("❓", Color::DarkGray)
                };

                formatted.push(format!(
                    "  📊 Rows: {} estimated {} vs {} actual ({})",
                    accuracy.0,
                    Color::DarkGray.paint(format!("{estimated}")),
                    accuracy.1.paint(format!("{actual}")),
                    if estimated > 0 {
                        format!("{:.1}x", actual as f64 / estimated as f64)
                    } else {
                        "N/A".to_string()
                    }
                ));
            } else {
                if let Some(examined) = metric.rows_examined {
                    formatted.push(format!(
                        "  🔍 Rows Examined: {}",
                        Color::Blue.paint(format!("{examined}"))
                    ));
                }
                if let Some(returned) = metric.rows_returned {
                    formatted.push(format!(
                        "  📤 Rows Returned: {}",
                        Color::Blue.paint(format!("{returned}"))
                    ));
                }
            }

            // Add loops information
            if let Some(loops) = metric.actual_loops {
                if loops > 1 {
                    let loop_color = if loops > 1000 {
                        Color::Red
                    } else if loops > 100 {
                        Color::Yellow
                    } else {
                        Color::Green
                    };
                    formatted.push(format!(
                        "  🔄 Loops: {}",
                        loop_color.paint(format!("{loops}"))
                    ));
                }
            }

            // Add efficiency information
            if let Some(efficiency) = metric.efficiency_percent {
                let efficiency_color = if efficiency >= 50.0 {
                    Color::Green
                } else if efficiency >= 10.0 {
                    Color::Yellow
                } else {
                    Color::Red
                };
                formatted.push(format!(
                    "  📊 Efficiency: {}",
                    efficiency_color.paint(format!("{efficiency:.1}%"))
                ));
            }

            // Add filter conditions
            if !metric.filter_conditions.is_empty() {
                formatted.push(format!(
                    "  🔍 Filters: {}",
                    Color::Yellow.paint(metric.filter_conditions.join("; "))
                ));
            }

            // Add join conditions
            if !metric.join_conditions.is_empty() {
                formatted.push(format!(
                    "  🔗 Joins: {}",
                    Color::Cyan.paint(metric.join_conditions.join("; "))
                ));
            }

            // Add warnings
            for warning in &metric.warnings {
                formatted.push(format!("  🚨 {}", Color::Red.paint(warning)));
            }

            // Add recommendations
            for recommendation in &metric.recommendations {
                formatted.push(format!("  💡 {}", Color::Cyan.paint(recommendation)));
            }

            formatted.push(String::new()); // Empty line between metrics
        }

        // Add comprehensive recommendations
        let comprehensive_recommendations =
            Self::generate_comprehensive_recommendations(metrics, overall_score);
        if !comprehensive_recommendations.is_empty() {
            formatted.push(format!(
                "🎯 {}",
                Color::White
                    .bold()
                    .paint("Performance Optimization Summary:")
            ));
            formatted.push(String::new());
            for recommendation in comprehensive_recommendations {
                formatted.push(recommendation);
            }
        }

        formatted
    }

    /// Generate performance dashboard summary
    pub fn generate_performance_dashboard(
        metrics: &[PerformanceMetrics],
        overall_score: u8,
    ) -> Vec<String> {
        let mut dashboard = Vec::new();

        dashboard.push(String::new());
        dashboard.push(format!(
            "📈 {}",
            Color::White.bold().paint("Performance Dashboard:")
        ));
        dashboard.push("─".repeat(50));

        // Performance level distribution
        let mut excellent_count = 0;
        let mut good_count = 0;
        let mut warning_count = 0;
        let mut poor_count = 0;
        let mut critical_count = 0;

        for metric in metrics {
            match metric.performance_level {
                PerformanceLevel::Excellent => excellent_count += 1,
                PerformanceLevel::Good => good_count += 1,
                PerformanceLevel::Warning => warning_count += 1,
                PerformanceLevel::Poor => poor_count += 1,
                PerformanceLevel::Critical => critical_count += 1,
            }
        }

        dashboard.push(format!(
            "🟢 Excellent Operations: {}",
            Color::Green.paint(format!("{excellent_count}"))
        ));
        dashboard.push(format!(
            "🟢 Good Operations: {}",
            Color::LightGreen.paint(format!("{good_count}"))
        ));
        if warning_count > 0 {
            dashboard.push(format!(
                "🟡 Warning Operations: {}",
                Color::Yellow.paint(format!("{warning_count}"))
            ));
        }
        if poor_count > 0 {
            dashboard.push(format!(
                "🟠 Poor Operations: {}",
                Color::LightRed.paint(format!("{poor_count}"))
            ));
        }
        if critical_count > 0 {
            dashboard.push(format!(
                "🔴 Critical Operations: {}",
                Color::Red.paint(format!("{critical_count}"))
            ));
        }

        // Add contextual statistics
        let total_tables = metrics
            .iter()
            .filter_map(|m| m.table_name.as_ref())
            .collect::<std::collections::HashSet<_>>()
            .len();
        let total_indexes = metrics.iter().filter_map(|m| m.index_name.as_ref()).count();
        let total_filters = metrics
            .iter()
            .map(|m| m.filter_conditions.len())
            .sum::<usize>();
        let total_joins = metrics
            .iter()
            .map(|m| m.join_conditions.len())
            .sum::<usize>();

        // Performance statistics
        let total_warnings = metrics.iter().map(|m| m.warnings.len()).sum::<usize>();
        let total_recommendations = metrics
            .iter()
            .map(|m| m.recommendations.len())
            .sum::<usize>();

        dashboard.push(String::new());
        dashboard.push(format!("📊 Total Operations: {}", metrics.len()));
        if total_tables > 0 {
            dashboard.push(format!(
                "🏷️  Tables Involved: {}",
                Color::Blue.paint(format!("{total_tables}"))
            ));
        }
        if total_indexes > 0 {
            dashboard.push(format!(
                "🔍 Indexes Used: {}",
                Color::Green.paint(format!("{total_indexes}"))
            ));
        }
        if total_filters > 0 {
            dashboard.push(format!(
                "🔍 Filter Conditions: {}",
                Color::Yellow.paint(format!("{total_filters}"))
            ));
        }
        if total_joins > 0 {
            dashboard.push(format!(
                "🔗 Join Operations: {}",
                Color::Cyan.paint(format!("{total_joins}"))
            ));
        }
        if total_warnings > 0 {
            dashboard.push(format!(
                "⚠️  Total Warnings: {}",
                Color::Red.paint(format!("{total_warnings}"))
            ));
        }
        if total_recommendations > 0 {
            dashboard.push(format!(
                "💡 Optimization Opportunities: {}",
                Color::Cyan.paint(format!("{total_recommendations}"))
            ));
        }

        // Performance grade
        let grade = if overall_score >= 90 {
            ("A+", Color::Green)
        } else if overall_score >= 80 {
            ("A", Color::Green)
        } else if overall_score >= 70 {
            ("B", Color::LightGreen)
        } else if overall_score >= 60 {
            ("C", Color::Yellow)
        } else if overall_score >= 50 {
            ("D", Color::LightRed)
        } else {
            ("F", Color::Red)
        };

        dashboard.push(String::new());
        dashboard.push(format!(
            "🎓 Performance Grade: {}",
            grade.1.bold().paint(grade.0)
        ));

        // Performance status
        let status = if overall_score >= 80 {
            ("✅ Excellent Performance", Color::Green)
        } else if overall_score >= 60 {
            ("⚠️  Needs Attention", Color::Yellow)
        } else {
            ("🚨 Requires Optimization", Color::Red)
        };

        dashboard.push(format!("🏆 Status: {}", status.1.bold().paint(status.0)));
        dashboard.push("─".repeat(50));

        dashboard
    }

    /// Generate comprehensive optimization recommendations
    pub fn generate_comprehensive_recommendations(
        metrics: &[PerformanceMetrics],
        overall_score: u8,
    ) -> Vec<String> {
        let mut recommendations = Vec::new();

        // Analyze patterns across all metrics
        let has_table_scans = metrics.iter().any(|m| {
            m.operation_type.contains("Seq Scan")
                || m.operation_type.contains("scan table")
                || m.warnings.iter().any(|w| w.contains("Full table scan"))
        });

        let has_slow_operations = metrics
            .iter()
            .any(|m| m.time_ms.is_some_and(|t| t > 100.0) || m.cost_score > 1000.0);

        let has_inefficient_operations = metrics
            .iter()
            .any(|m| m.efficiency_percent.is_some_and(|e| e < 10.0));

        let has_sort_spill = metrics
            .iter()
            .any(|m| m.warnings.iter().any(|w| w.contains("spilled to disk")));

        // Priority recommendations based on overall score
        if overall_score < 60 {
            recommendations.push(format!("🚨 {}: This query has significant performance issues and requires immediate attention.",
                Color::Red.bold().paint("CRITICAL")
            ));
        } else if overall_score < 80 {
            recommendations.push(format!(
                "⚠️  {}: This query has performance issues that should be addressed.",
                Color::Yellow.bold().paint("WARNING")
            ));
        }

        // Specific pattern-based recommendations
        if has_table_scans {
            recommendations.push(format!("🔍 {}: Add appropriate indexes to eliminate full table scans. Consider composite indexes for multi-column WHERE clauses.",
                Color::Cyan.paint("INDEX OPTIMIZATION")
            ));
        }

        if has_slow_operations {
            recommendations.push(format!("⏱️  {}: Review query structure and consider query rewriting, partitioning, or hardware upgrades.",
                Color::Cyan.paint("EXECUTION TIME")
            ));
        }

        if has_inefficient_operations {
            recommendations.push(format!("📊 {}: Improve WHERE clause selectivity and consider adding more specific filters.",
                Color::Cyan.paint("FILTER EFFICIENCY")
            ));
        }

        if has_sort_spill {
            recommendations.push(format!(
                "💾 {}: Increase work_mem setting or add indexes to support ORDER BY clauses.",
                Color::Cyan.paint("MEMORY OPTIMIZATION")
            ));
        }

        // General recommendations based on score ranges
        match overall_score {
            90..=100 => {
                recommendations.push(format!(
                    "✨ {}: Excellent performance! Monitor regularly to maintain this level.",
                    Color::Green.paint("MONITORING")
                ));
            }
            80..=89 => {
                recommendations.push(format!(
                    "👍 {}: Good performance with minor optimization opportunities.",
                    Color::LightGreen.paint("FINE-TUNING")
                ));
            }
            60..=79 => {
                recommendations.push(format!(
                    "🔧 {}: Consider database statistics updates and index maintenance.",
                    Color::Yellow.paint("MAINTENANCE")
                ));
            }
            40..=59 => {
                recommendations.push(format!(
                    "🏗️  {}: Review database schema design and consider query restructuring.",
                    Color::LightRed.paint("RESTRUCTURING")
                ));
            }
            _ => {
                recommendations.push(format!("🆘 {}: Comprehensive performance review needed. Consider consulting a database specialist.",
                    Color::Red.paint("CRITICAL REVIEW")
                ));
            }
        }

        // Add general best practices if there are issues
        if overall_score < 80 {
            recommendations.push(String::new());
            recommendations.push(format!(
                "📚 {}",
                Color::White.bold().paint("General Best Practices:")
            ));
            recommendations.push(
                "   • Update table statistics regularly (ANALYZE/UPDATE STATISTICS)".to_string(),
            );
            recommendations.push("   • Monitor index usage and remove unused indexes".to_string());
            recommendations
                .push("   • Consider query caching for frequently executed queries".to_string());
            recommendations.push("   • Review application-level caching strategies".to_string());
            recommendations
                .push("   • Use EXPLAIN ANALYZE for detailed execution metrics".to_string());
        }

        recommendations
    }
}

/// A plan as plain text for a file or a pipe: no colour codes, no emoji, and
/// no performance grade or status line (those are a terminal's decoration,
/// and a file keeps only what a plan says).
pub fn plain_plan_rows(rows: &[Vec<String>]) -> Vec<Vec<String>> {
    rows.iter()
        .filter_map(|row| {
            let cells: Vec<String> = row.iter().map(|cell| plain_plan_text(cell)).collect();
            let line = cells.first().map(|c| c.trim_start()).unwrap_or("");
            let decoration = line.starts_with("Performance Grade:")
                || [
                    "Excellent Performance",
                    "Needs Attention",
                    "Requires Optimization",
                ]
                .iter()
                .any(|status| line == format!("Status: {status}"));
            (!decoration).then_some(cells)
        })
        .collect()
}

fn plain_plan_text(text: &str) -> String {
    // colour codes: ESC [ ... final byte
    let mut without_codes = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for next in chars.by_ref() {
                    if ('\u{40}'..='\u{7e}').contains(&next) {
                        break;
                    }
                }
            }
            continue;
        }
        without_codes.push(c);
    }
    // emoji and pictographs (and their joiners), with the one space after them
    let is_emoji = |c: char| {
        matches!(c as u32,
            0x1F000..=0x1FAFF | 0x2600..=0x27BF | 0x2B00..=0x2BFF | 0xFE00..=0xFE0F | 0x200D)
    };
    let mut plain = String::with_capacity(without_codes.len());
    let mut after_emoji = false;
    for c in without_codes.chars() {
        if is_emoji(c) {
            after_emoji = true;
            continue;
        }
        if after_emoji && c == ' ' {
            after_emoji = false;
            // `⚠️  Needs` keeps no leading gap either
            continue;
        }
        after_emoji = false;
        plain.push(c);
    }
    plain
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_performance_level_colors() {
        assert_eq!(PerformanceLevel::Excellent.color(), Color::Green);
        assert_eq!(PerformanceLevel::Critical.color(), Color::Red);
        assert_eq!(PerformanceLevel::Warning.color(), Color::Yellow);
    }

    #[test]
    fn test_performance_metrics_new() {
        let metric = PerformanceMetrics::new("Test Operation".to_string());
        assert_eq!(metric.operation_type, "Test Operation");
        assert_eq!(metric.performance_level, PerformanceLevel::Good);
        assert_eq!(metric.cost_score, 0.0);
    }

    #[test]
    fn test_calculate_efficiency() {
        let mut metric = PerformanceMetrics::new("Test".to_string());
        metric.rows_examined = Some(1000);
        metric.rows_returned = Some(100);
        metric.calculate_efficiency();
        assert_eq!(metric.efficiency_percent, Some(10.0));
    }

    #[test]
    fn test_mysql_performance_level_calculation() {
        let metric = PerformanceMetrics::new("Test".to_string());
        assert_eq!(
            PerformanceAnalyzer::calculate_mysql_performance_level(&metric, "ALL"),
            PerformanceLevel::Critical
        );
        assert_eq!(
            PerformanceAnalyzer::calculate_mysql_performance_level(&metric, "const"),
            PerformanceLevel::Excellent
        );
        assert_eq!(
            PerformanceAnalyzer::calculate_mysql_performance_level(&metric, "ref"),
            PerformanceLevel::Good
        );
    }

    #[test]
    fn test_sqlite_performance_level_calculation() {
        assert_eq!(
            PerformanceAnalyzer::calculate_sqlite_performance_level("SCAN TABLE users"),
            PerformanceLevel::Critical
        );
        assert_eq!(
            PerformanceAnalyzer::calculate_sqlite_performance_level(
                "SEARCH TABLE users USING INDEX"
            ),
            PerformanceLevel::Good
        );
        assert_eq!(
            PerformanceAnalyzer::calculate_sqlite_performance_level(
                "SEARCH TABLE users USING COVERING INDEX"
            ),
            PerformanceLevel::Excellent
        );
        // Modern SQLite 3.36+ wording (omits TABLE, uses USE TEMP B-TREE)
        assert_eq!(
            PerformanceAnalyzer::calculate_sqlite_performance_level("SCAN users"),
            PerformanceLevel::Critical
        );
        assert_eq!(
            PerformanceAnalyzer::calculate_sqlite_performance_level(
                "SEARCH users USING INDEX idx_users_email (email=?)"
            ),
            PerformanceLevel::Good
        );
        assert_eq!(
            PerformanceAnalyzer::calculate_sqlite_performance_level(
                "SEARCH users USING COVERING INDEX idx_users_email (email=?)"
            ),
            PerformanceLevel::Excellent
        );
        assert_eq!(
            PerformanceAnalyzer::calculate_sqlite_performance_level(
                "SEARCH users USING INTEGER PRIMARY KEY (rowid=?)"
            ),
            PerformanceLevel::Excellent
        );
        assert_eq!(
            PerformanceAnalyzer::calculate_sqlite_performance_level("USE TEMP B-TREE FOR ORDER BY"),
            PerformanceLevel::Warning
        );
        assert_eq!(
            PerformanceAnalyzer::calculate_sqlite_performance_level(
                "USING TEMPORARY B-TREE FOR ORDER BY"
            ),
            PerformanceLevel::Warning
        );
    }

    #[test]
    fn test_analyze_sqlite_plan_modern_wording_populates_findings() {
        let rows = vec![
            vec![
                "id".into(),
                "parent".into(),
                "notused".into(),
                "detail".into(),
            ],
            vec!["2".into(), "0".into(), "0".into(), "SCAN users".into()],
            vec![
                "5".into(),
                "0".into(),
                "0".into(),
                "SEARCH orders USING INDEX idx_orders_user (user_id=?)".into(),
            ],
            vec![
                "9".into(),
                "0".into(),
                "0".into(),
                "USE TEMP B-TREE FOR ORDER BY".into(),
            ],
        ];

        let metrics = PerformanceAnalyzer::analyze_sqlite_plan(&rows);
        assert_eq!(metrics.len(), 3);

        assert_eq!(metrics[0].operation_type, "Full table scan");
        assert_eq!(metrics[0].table_name.as_deref(), Some("users"));
        assert_eq!(metrics[0].performance_level, PerformanceLevel::Critical);
        assert!(!metrics[0].warnings.is_empty());

        assert_eq!(metrics[1].operation_type, "Index search");
        assert_eq!(metrics[1].table_name.as_deref(), Some("orders"));
        assert_eq!(metrics[1].index_name.as_deref(), Some("idx_orders_user"));
        assert_eq!(metrics[1].performance_level, PerformanceLevel::Good);
        assert!(metrics[1].warnings.is_empty());

        assert_eq!(metrics[2].operation_type, "Temporary B-tree");
        assert_eq!(metrics[2].performance_level, PerformanceLevel::Warning);
        assert!(!metrics[2].warnings.is_empty());
    }

    #[test]
    fn test_analyze_mysql_plan_traverses_nested_wrappers_and_string_costs() {
        let plan = serde_json::json!({
            "query_block": {
                "select_id": 1,
                "cost_info": { "query_cost": "12.50" },
                "ordering_operation": {
                    "using_filesort": true,
                    "nested_loop": [
                        {
                            "table": {
                                "table_name": "customers",
                                "access_type": "ALL",
                                "rows_examined_per_scan": 1000,
                                "filtered": "5.00",
                                "cost_info": {
                                    "read_cost": "10.00",
                                    "eval_cost": "100.00",
                                    "prefix_cost": "110.00"
                                }
                            }
                        },
                        {
                            "table": {
                                "table_name": "orders",
                                "access_type": "ref",
                                "key": "idx_customer",
                                "rows_examined_per_scan": 3,
                                "cost_info": {
                                    "read_cost": "2.00",
                                    "eval_cost": "1.00",
                                    "prefix_cost": "400.00"
                                }
                            }
                        }
                    ]
                }
            }
        });

        let metrics = PerformanceAnalyzer::analyze_mysql_plan(&plan);
        assert_eq!(metrics.len(), 3);

        assert_eq!(metrics[0].operation_type, "Sort");
        assert_eq!(metrics[0].performance_level, PerformanceLevel::Warning);
        assert!(metrics[0].warnings.iter().any(|w| w.contains("filesort")));

        assert_eq!(metrics[1].operation_type, "Full table scan");
        assert_eq!(metrics[1].table_name.as_deref(), Some("customers"));
        assert_eq!(metrics[1].performance_level, PerformanceLevel::Critical);
        assert_eq!(metrics[1].cost_score, 110.0);
        assert!(!metrics[1].warnings.is_empty());

        assert_eq!(metrics[2].operation_type, "Index lookup");
        assert_eq!(metrics[2].table_name.as_deref(), Some("orders"));
        assert_eq!(metrics[2].index_name.as_deref(), Some("idx_customer"));
        assert_eq!(metrics[2].performance_level, PerformanceLevel::Good);
        assert_eq!(metrics[2].cost_score, 3.0);
    }

    #[test]
    fn test_overall_score_calculation() {
        let mut metric1 = PerformanceMetrics::new("Test1".to_string());
        metric1.performance_level = PerformanceLevel::Excellent;

        let mut metric2 = PerformanceMetrics::new("Test2".to_string());
        metric2.performance_level = PerformanceLevel::Good;

        let metrics = vec![metric1, metric2];
        assert_eq!(PerformanceAnalyzer::calculate_overall_score(&metrics), 90);
    }

    #[test]
    fn test_performance_dashboard_generation() {
        let mut excellent_metric = PerformanceMetrics::new("Excellent Op".to_string());
        excellent_metric.performance_level = PerformanceLevel::Excellent;
        excellent_metric.cost_score = 10.0;
        excellent_metric.time_ms = Some(5.0);
        excellent_metric.rows_examined = Some(100);
        excellent_metric.rows_returned = Some(50);
        excellent_metric.efficiency_percent = Some(50.0);
        excellent_metric
            .recommendations
            .push("Test recommendation".to_string());

        let mut critical_metric = PerformanceMetrics::new("Critical Op".to_string());
        critical_metric.performance_level = PerformanceLevel::Critical;
        critical_metric.cost_score = 15000.0;
        critical_metric.time_ms = Some(2000.0);
        critical_metric.rows_examined = Some(10000);
        critical_metric.rows_returned = Some(1);
        critical_metric.efficiency_percent = Some(0.01);
        critical_metric
            .warnings
            .push("Full table scan detected".to_string());

        let metrics = vec![excellent_metric, critical_metric];

        let dashboard = PerformanceAnalyzer::generate_performance_dashboard(&metrics, 60);

        // Check that dashboard contains expected elements
        assert!(
            dashboard
                .iter()
                .any(|line| line.contains("Performance Dashboard:"))
        );
        assert!(
            dashboard
                .iter()
                .any(|line| line.contains("Excellent Operations:"))
        );
        assert!(
            dashboard
                .iter()
                .any(|line| line.contains("Critical Operations:"))
        );
        assert!(
            dashboard
                .iter()
                .any(|line| line.contains("Total Operations: 2"))
        );
        assert!(
            dashboard
                .iter()
                .any(|line| line.contains("Total Warnings:"))
        );
        assert!(
            dashboard
                .iter()
                .any(|line| line.contains("Optimization Opportunities:"))
        );
        assert!(
            dashboard
                .iter()
                .any(|line| line.contains("Performance Grade:"))
        );
        assert!(
            dashboard
                .iter()
                .any(|line| line.contains("Needs Attention"))
        );
    }

    #[test]
    fn test_comprehensive_recommendations() {
        let mut seq_scan_metric = PerformanceMetrics::new("Seq Scan".to_string());
        seq_scan_metric.performance_level = PerformanceLevel::Critical;
        seq_scan_metric.cost_score = 12000.0;
        seq_scan_metric.time_ms = Some(1500.0);
        seq_scan_metric.rows_examined = Some(100000);
        seq_scan_metric.rows_returned = Some(5);
        seq_scan_metric.efficiency_percent = Some(0.005);
        seq_scan_metric
            .recommendations
            .push("Add index".to_string());
        seq_scan_metric
            .warnings
            .push("Full table scan detected".to_string());
        seq_scan_metric
            .warnings
            .push("Sort spilled to disk".to_string());

        let metrics = vec![seq_scan_metric];

        let recommendations =
            PerformanceAnalyzer::generate_comprehensive_recommendations(&metrics, 30);

        // Check that comprehensive recommendations are generated
        assert!(recommendations.iter().any(|r| r.contains("CRITICAL")));
        assert!(
            recommendations
                .iter()
                .any(|r| r.contains("INDEX OPTIMIZATION"))
        );
        assert!(recommendations.iter().any(|r| r.contains("EXECUTION TIME")));
        assert!(
            recommendations
                .iter()
                .any(|r| r.contains("FILTER EFFICIENCY"))
        );
        assert!(
            recommendations
                .iter()
                .any(|r| r.contains("MEMORY OPTIMIZATION"))
        );
        assert!(
            recommendations
                .iter()
                .any(|r| r.contains("CRITICAL REVIEW"))
        );
        assert!(
            recommendations
                .iter()
                .any(|r| r.contains("General Best Practices"))
        );
    }

    #[test]
    fn test_excellent_performance_recommendations() {
        let mut index_scan_metric = PerformanceMetrics::new("Index Scan".to_string());
        index_scan_metric.performance_level = PerformanceLevel::Excellent;
        index_scan_metric.cost_score = 1.0;
        index_scan_metric.time_ms = Some(0.5);
        index_scan_metric.rows_examined = Some(10);
        index_scan_metric.rows_returned = Some(10);
        index_scan_metric.efficiency_percent = Some(100.0);

        let metrics = vec![index_scan_metric];

        let recommendations =
            PerformanceAnalyzer::generate_comprehensive_recommendations(&metrics, 95);

        // Check that monitoring recommendation is present for excellent performance
        assert!(recommendations.iter().any(|r| r.contains("MONITORING")));
        assert!(
            recommendations
                .iter()
                .any(|r| r.contains("Excellent performance"))
        );
        // Should not contain best practices section for excellent performance
        assert!(
            !recommendations
                .iter()
                .any(|r| r.contains("General Best Practices"))
        );
    }

    #[test]
    fn test_enhanced_formatting_output() {
        let mut test_metric = PerformanceMetrics::new("Test Operation".to_string());
        test_metric.performance_level = PerformanceLevel::Warning;
        test_metric.cost_score = 500.0;
        test_metric.time_ms = Some(150.0);
        test_metric.rows_examined = Some(1000);
        test_metric.rows_returned = Some(100);
        test_metric.efficiency_percent = Some(10.0);
        test_metric
            .recommendations
            .push("Test recommendation".to_string());
        test_metric.warnings.push("Test warning".to_string());

        let metrics = vec![test_metric];

        let formatted = PerformanceAnalyzer::format_metrics_with_colors(&metrics);

        // Check that enhanced formatting includes all sections
        assert!(
            formatted
                .iter()
                .any(|line| line.contains("Query Performance Analysis"))
        );
        assert!(
            formatted
                .iter()
                .any(|line| line.contains("Performance Dashboard:"))
        );
        assert!(
            formatted
                .iter()
                .any(|line| line.contains("Detailed Operation Analysis:"))
        );
        assert!(
            formatted
                .iter()
                .any(|line| line.contains("Performance Optimization Summary:"))
        );
        assert!(formatted.iter().any(|line| line.contains("Duration:")));
        assert!(formatted.iter().any(|line| line.contains("Cost:")));
        assert!(formatted.iter().any(|line| line.contains("Rows Examined:")));
        assert!(formatted.iter().any(|line| line.contains("Rows Returned:")));
        assert!(formatted.iter().any(|line| line.contains("Efficiency:")));
    }

    #[test]
    fn plain_plan_rows_have_no_colour_emoji_or_grade() {
        let metrics = vec![PerformanceMetrics::new("Seq Scan".to_string())];
        let colored = PerformanceAnalyzer::format_metrics_with_colors(&metrics);
        assert!(colored.iter().any(|l| l.contains('\u{1b}')));
        let rows: Vec<Vec<String>> = colored.into_iter().map(|l| vec![l]).collect();
        let plain = plain_plan_rows(&rows);
        let text: String = plain
            .iter()
            .map(|r| r[0].clone())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!text.contains('\u{1b}'), "{text}");
        assert!(
            !text.contains("Performance Grade") && !text.contains("Status:"),
            "{text}"
        );
        assert!(
            text.chars()
                .all(|c| !matches!(c as u32, 0x1F000..=0x1FAFF | 0x2600..=0x27BF)),
            "{text}"
        );
        assert!(text.contains("Query Performance Analysis"), "{text}");
        assert!(text.starts_with("Query Performance Analysis"), "{text}");
    }
}
