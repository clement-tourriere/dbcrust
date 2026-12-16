//! The results of a Python cursor, without Python.
//!
//! `PyCursor` (feature `python`) keeps its state in [`CursorResults`] and
//! splits `executescript` input with [`split_cursor_script`]. Both live here,
//! outside the feature gate, so their tests run in every `cargo test`.

use crate::database::{ConnectionInfo, DatabaseType, DisplayRows, InfluxLanguage};

/// One statement's response as the cursor keeps it: its own header and its
/// own data rows, so `nextset` can switch both together.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CursorSet {
    pub columns: Vec<String>,
    /// Data rows; `None` is a SQL NULL, an empty or `"NULL"` string is a string.
    pub rows: Vec<Vec<Option<String>>>,
    /// The result holds less than the statement returned: the automatic row
    /// limit (`default_limit`) or the engine's own ceiling cut it. Python
    /// reads it as `truncated` (and is warned when it is true).
    pub truncated: bool,
}

impl CursorSet {
    /// Split a display result (header row first, then data rows) into its
    /// two parts, turning the cells its mask marks into `None`. An empty
    /// response is a set with no columns and no rows.
    pub fn from_display(display: DisplayRows) -> Self {
        let DisplayRows {
            rows,
            nulls,
            empty_columns,
            cut,
        } = display;
        // trailing rows that are messages for people are not data
        let mut rows = rows;
        rows.truncate(rows.len().saturating_sub(nulls.trailing_notes()).max(1));
        let mut records = rows.into_iter();
        // a result with no row has no header row: its columns, when known,
        // travel on their own
        let columns = records.next().unwrap_or(empty_columns);
        Self {
            columns,
            truncated: cut,
            rows: records
                .enumerate()
                .map(|(r, row)| {
                    row.into_iter()
                        .enumerate()
                        .map(|(c, cell)| {
                            // NULL stays None; a decorated cell is its complete
                            // undecorated text
                            (!nulls.is_null(r, c))
                                .then(|| nulls.machine(r, c).map_or(cell, str::to_string))
                        })
                        .collect()
                })
                .collect(),
        }
    }
}

/// The sets a cursor holds and where its read position is.
#[derive(Debug, Default)]
pub struct CursorResults {
    sets: Vec<CursorSet>,
    set_index: usize,
    row_index: usize,
}

impl CursorResults {
    /// Replace everything and rewind.
    pub fn install(&mut self, sets: Vec<CursorSet>) {
        self.sets = sets;
        self.set_index = 0;
        self.row_index = 0;
    }

    /// The set `fetch*`, `description` and `rowcount` read, if any.
    pub fn current(&self) -> Option<&CursorSet> {
        self.sets.get(self.set_index)
    }

    /// Number of sets held.
    pub fn set_count(&self) -> usize {
        self.sets.len()
    }

    /// Rows already read from the current set.
    pub fn position(&self) -> usize {
        self.row_index
    }

    /// The next unread row of the current set with its columns.
    pub fn fetch_one(&mut self) -> Option<(Vec<Option<String>>, Vec<String>)> {
        let set = self.sets.get(self.set_index)?;
        let data = set.rows.get(self.row_index)?.clone();
        let columns = set.columns.clone();
        self.row_index += 1;
        Some((data, columns))
    }

    /// Every unread row of the current set, each with its columns.
    pub fn fetch_rest(&mut self) -> Vec<(Vec<Option<String>>, Vec<String>)> {
        let Some(set) = self.sets.get(self.set_index) else {
            return Vec::new();
        };
        let rows = set
            .rows
            .iter()
            .skip(self.row_index)
            .map(|data| (data.clone(), set.columns.clone()))
            .collect();
        self.row_index = set.rows.len();
        rows
    }

    /// Move to the next set, even if rows of the current one were not read.
    /// Returns false, changing nothing, when there is none.
    pub fn next_set(&mut self) -> bool {
        if self.set_index + 1 < self.sets.len() {
            self.set_index += 1;
            self.row_index = 0;
            true
        } else {
            false
        }
    }

    pub fn row_count(&self) -> usize {
        self.current().map_or(0, |set| set.rows.len())
    }

    /// The current set was cut short by a limit.
    pub fn truncated(&self) -> bool {
        self.current().is_some_and(|set| set.truncated)
    }

    pub fn description(&self) -> Vec<String> {
        self.current()
            .map(|set| set.columns.clone())
            .unwrap_or_default()
    }
}

/// The statements of a script, split the way the CLI splits its own: SQL on
/// top-level semicolons (quotes and comments respected), the line-oriented
/// languages by their own splitters. MongoDB, Elasticsearch and White Dragon
/// take the same quote- and comment-aware split, so `;` inside a JSON string
/// or a comment never ends a statement; only Flux, which has no statement
/// separator, stays one statement.
pub fn split_cursor_script(info: Option<&ConnectionInfo>, script: &str) -> Vec<String> {
    let Some(info) = info else {
        return crate::sql_buffer::split_statements(script);
    };
    match info.database_type {
        DatabaseType::Redis => crate::redis_command::split_script(script),
        DatabaseType::S3 => crate::s3_command::split_script(script),
        DatabaseType::DynamoDB => crate::dynamodb_command::split_script(script),
        DatabaseType::CloudWatchLogs => crate::cloudwatch_command::split_script(script),
        DatabaseType::InfluxDB
            if InfluxLanguage::from_options(&info.options) == InfluxLanguage::Flux =>
        {
            vec![script.to_string()]
        }
        _ => crate::sql_buffer::split_statements_for(
            script,
            crate::sql_buffer::runs_executable_comments(Some(&info.database_type)),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    fn display(rows: &[&[&str]]) -> Vec<Vec<String>> {
        rows.iter()
            .map(|row| row.iter().map(|cell| cell.to_string()).collect())
            .collect()
    }

    fn cells(row: &[&str]) -> Vec<Option<String>> {
        row.iter().map(|cell| Some(cell.to_string())).collect()
    }

    fn set(columns: &[&str], rows: &[&[&str]]) -> CursorSet {
        CursorSet {
            columns: columns.iter().map(|c| c.to_string()).collect(),
            rows: rows.iter().map(|row| cells(row)).collect(),
            truncated: false,
        }
    }

    fn info(database_type: DatabaseType) -> ConnectionInfo {
        ConnectionInfo {
            database_type,
            ..ConnectionInfo::default()
        }
    }

    #[rstest]
    #[case::empty_response(vec![], set(&[], &[]))]
    #[case::header_only(display(&[&["a", "b"]]), set(&["a", "b"], &[]))]
    #[case::rows(display(&[&["a"], &["1"], &["2"]]), set(&["a"], &[&["1"], &["2"]]))]
    fn from_display_splits_header_from_rows(
        #[case] input: Vec<Vec<String>>,
        #[case] expected: CursorSet,
    ) {
        assert_eq!(
            CursorSet::from_display(DisplayRows::without_nulls(input)),
            expected
        );
    }

    /// A decorated cell is its complete undecorated text, a missing field is
    /// None, a message row at the end is not data, and a result with no row
    /// has its columns.
    #[test]
    fn from_display_uses_the_machine_text_and_drops_messages() {
        let rows = DisplayRows::without_nulls(display(&[
            &["id", "tags", "gone"],
            &["1", "[a, b] (2)", ""],
            &["(0 rows)", "", ""],
        ]))
        .with_machine_cells([(0, 1, r#"["a","b"]"#.to_string())])
        .with_null_cells([(0, 2)])
        .with_trailing_notes(1);
        let set = CursorSet::from_display(rows);
        assert_eq!(set.columns, ["id", "tags", "gone"]);
        assert_eq!(
            set.rows,
            vec![vec![
                Some("1".to_string()),
                Some(r#"["a","b"]"#.to_string()),
                None
            ]]
        );

        let empty = CursorSet::from_display(DisplayRows {
            empty_columns: vec!["a".to_string(), "b".to_string()],
            ..DisplayRows::default()
        });
        assert_eq!(empty, set_of(&["a", "b"]));

        // a result a limit cut says so
        let cut = CursorSet::from_display(
            DisplayRows::without_nulls(vec![vec!["a".into()], vec!["1".into()]]).with_cut(true),
        );
        assert!(cut.truncated);
        let mut results = CursorResults::default();
        results.install(vec![cut]);
        assert!(results.truncated());
        assert!(!CursorSet::default().truncated);
    }

    fn set_of(columns: &[&str]) -> CursorSet {
        set(columns, &[])
    }

    #[test]
    fn from_display_turns_the_masked_cells_into_none() {
        use crate::database::StructuredQueryResult;
        // Whatever text stands for NULL in the display rows, only the masked
        // cells become None: "", "NULL" and "\\N" strings stay strings
        for null_text in ["", "NULL", "\\N"] {
            let result = StructuredQueryResult {
                columns: vec!["a".into(), "b".into(), "c".into(), "d".into()],
                rows: vec![
                    vec![
                        None,
                        Some("".into()),
                        Some("NULL".into()),
                        Some("\\N".into()),
                    ],
                    vec![Some("x".into()), None, None, None],
                ],
            };
            let set = CursorSet::from_display(result.into_display(null_text));
            assert_eq!(set.columns, vec!["a", "b", "c", "d"]);
            assert_eq!(
                set.rows,
                vec![
                    vec![
                        None,
                        Some("".into()),
                        Some("NULL".into()),
                        Some("\\N".into())
                    ],
                    vec![Some("x".into()), None, None, None],
                ],
                "null text {null_text:?}"
            );
        }
    }

    #[rstest]
    #[case::quoted_semicolon("SELECT 'a;b' AS a; SELECT 2", &["SELECT 'a;b' AS a", "SELECT 2"])]
    #[case::comments("SELECT 1 -- ; not a split\n; /* ; */ SELECT 2", &["SELECT 1 -- ; not a split", "/* ; */ SELECT 2"])]
    #[case::trailing_and_blank(" ;; SELECT 1 ;; ", &["SELECT 1"])]
    #[case::empty("  ", &[])]
    fn sql_script_is_split_on_top_level_semicolons(
        #[case] script: &str,
        #[case] expected: &[&str],
    ) {
        assert_eq!(split_cursor_script(None, script), expected);
    }

    #[rstest]
    #[case::mongodb_commands(
        DatabaseType::MongoDB,
        "db.a.find({\"x\": 1}); db.b.find()",
        &["db.a.find({\"x\": 1})", "db.b.find()"]
    )]
    #[case::mongodb_semicolon_in_json_string(
        DatabaseType::MongoDB,
        "db.a.find({\"x\": \"a;b\"}); SELECT * FROM b; DROP COLLECTION IF EXISTS c",
        &["db.a.find({\"x\": \"a;b\"})", "SELECT * FROM b", "DROP COLLECTION IF EXISTS c"]
    )]
    #[case::mongodb_one_statement(DatabaseType::MongoDB, "db.a.find();", &["db.a.find()"])]
    #[case::elasticsearch(
        DatabaseType::Elasticsearch,
        "SELECT 'x;y' FROM a; SELECT 2 FROM b",
        &["SELECT 'x;y' FROM a", "SELECT 2 FROM b"]
    )]
    #[case::white_dragon(
        DatabaseType::WhiteDragon,
        "SELECT 1; SELECT 2 -- ; no\n",
        &["SELECT 1", "SELECT 2 -- ; no"]
    )]
    #[case::redis_by_line(DatabaseType::Redis, "GET a;b\nGET c", &["GET a;b", "GET c"])]
    fn engines_split_with_their_own_rules(
        #[case] engine: DatabaseType,
        #[case] script: &str,
        #[case] expected: &[&str],
    ) {
        assert_eq!(split_cursor_script(Some(&info(engine)), script), expected);
    }

    #[test]
    fn flux_script_stays_one_statement() {
        let mut flux = info(DatabaseType::InfluxDB);
        flux.options.insert("version".to_string(), "2".to_string());
        let script = "from(bucket: \"a\"); |> range(start: -1h)";
        assert_eq!(split_cursor_script(Some(&flux), script), vec![script]);
    }

    #[test]
    fn nextset_switches_columns_and_rewinds() {
        let mut cursor = CursorResults::default();
        cursor.install(vec![
            set(&["a"], &[&["1"], &["2"]]),
            set(&["b", "c"], &[&["3", "4"], &["5", "6"]]),
        ]);
        assert_eq!(cursor.description(), vec!["a"]);
        assert_eq!(cursor.row_count(), 2);

        let (row, columns) = cursor.fetch_one().unwrap();
        assert_eq!((row, columns), (cells(&["1"]), vec!["a".to_string()]));
        // The unread second row does not stop the advance
        assert!(cursor.next_set());
        assert_eq!(cursor.position(), 0);
        assert_eq!(cursor.description(), vec!["b", "c"]);
        assert_eq!(cursor.row_count(), 2);

        let (row, columns) = cursor.fetch_one().unwrap();
        assert_eq!(row, cells(&["3", "4"]));
        assert_eq!(columns, vec!["b", "c"]);
        let rest = cursor.fetch_rest();
        assert_eq!(rest.len(), 1);
        assert_eq!(rest[0].0, cells(&["5", "6"]));
        assert!(cursor.fetch_rest().is_empty());
        assert!(cursor.fetch_one().is_none());

        // At the end: false, and nothing changes
        assert!(!cursor.next_set());
        assert!(!cursor.next_set());
        assert_eq!(cursor.description(), vec!["b", "c"]);
        assert_eq!(cursor.row_count(), 2);
    }

    #[test]
    fn header_only_set_keeps_its_columns_and_has_no_rows() {
        let mut cursor = CursorResults::default();
        cursor.install(vec![
            set(&["a"], &[&["1"], &["2"], &["3"]]),
            set(&["b"], &[]),
        ]);
        assert_eq!(cursor.fetch_one().unwrap().0, cells(&["1"]));
        assert_eq!(cursor.fetch_rest().len(), 2);
        assert!(cursor.next_set());
        assert_eq!(cursor.description(), vec!["b"]);
        assert_eq!(cursor.row_count(), 0);
        assert!(cursor.fetch_rest().is_empty());
    }

    #[test]
    fn install_replaces_everything_and_empty_cursor_reads_nothing() {
        let mut cursor = CursorResults::default();
        assert!(cursor.fetch_one().is_none());
        assert!(!cursor.next_set());
        assert!(cursor.description().is_empty());
        assert_eq!(cursor.row_count(), 0);

        cursor.install(vec![set(&["a"], &[&["1"]]), set(&["b"], &[&["2"]])]);
        assert!(cursor.next_set());
        cursor.fetch_one();
        cursor.install(vec![set(&["z"], &[&["7"]])]);
        assert_eq!((cursor.set_count(), cursor.position()), (1, 0));
        assert_eq!(cursor.description(), vec!["z"]);
        assert!(!cursor.next_set());

        cursor.install(Vec::new());
        assert_eq!(cursor.set_count(), 0);
        assert!(cursor.description().is_empty());
    }
}
