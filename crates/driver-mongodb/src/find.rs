//! The pure half of `find`: the options sent to the server and the table
//! built from the documents that come back. Nothing here talks to MongoDB, so
//! the column and cell rules are tested without a server.

use std::borrow::Cow;
use std::collections::BTreeSet;

use bson::{Bson, Document};
use dbcrust_core::database::{DatabaseError, StructuredQueryResult};
use dbcrust_core::mongodb_command::Find;
use dbcrust_core::mongodb_sql::MongoSelect;
use mongodb::options::FindOptions;

/// Everything one `find` sends to the server. The same value drives the
/// request and the column layout, so they cannot disagree.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct FindPlan {
    pub filter: Document,
    pub projection: Option<Document>,
    /// Key order is the sort order.
    pub sort: Option<Document>,
    pub skip: Option<u64>,
    /// Always positive when set: MongoDB reads `limit(0)` as "no limit";
    /// `None` is no limit at all.
    pub limit: Option<i64>,
}

fn parse_document(text: &str, what: &str) -> Result<Document, DatabaseError> {
    // Deserialising straight into a `Document` keeps the keys in text order,
    // which a sort specification depends on.
    serde_json::from_str::<Document>(text)
        .map_err(|e| DatabaseError::QueryError(format!("Invalid {what} JSON: {e}")))
}

fn checked_limit(limit: Option<i64>) -> Result<Option<i64>, DatabaseError> {
    match limit {
        None => Ok(None),
        Some(limit) if limit > 0 => Ok(Some(limit)),
        Some(limit) => Err(DatabaseError::QueryError(format!(
            "limit must be a positive integer, got {limit} (MongoDB treats a limit of 0 as no limit)"
        ))),
    }
}

impl FindPlan {
    /// Every document.
    pub fn everything() -> Self {
        Self {
            filter: Document::new(),
            projection: None,
            sort: None,
            skip: None,
            limit: None,
        }
    }

    /// From a translated SQL `SELECT`. `LIMIT 0` gives a plan with limit 1
    /// that the caller must not send: it answers LIMIT 0 itself (an empty
    /// table) because MongoDB reads `limit(0)` as "no limit".
    pub fn from_select(select: &MongoSelect) -> Result<Self, DatabaseError> {
        let limit = match select.limit {
            None => None,
            Some(n) => Some(
                i64::try_from(n)
                    .map_err(|_| DatabaseError::QueryError("LIMIT is too large".to_string()))?
                    .max(1),
            ),
        };
        Ok(Self {
            filter: select
                .filter
                .as_deref()
                .map(|text| parse_document(text, "filter"))
                .transpose()?
                .unwrap_or_default(),
            projection: select
                .projection
                .as_deref()
                .map(|text| parse_document(text, "projection"))
                .transpose()?,
            sort: select
                .sort
                .as_deref()
                .map(|text| parse_document(text, "sort"))
                .transpose()?,
            skip: select.skip,
            limit,
        })
    }

    /// From raw JSON texts (the `\find` command and `mongo_find`).
    pub fn from_json(
        filter: Option<&str>,
        projection: Option<&str>,
        limit: Option<i64>,
    ) -> Result<Self, DatabaseError> {
        Ok(Self {
            filter: filter
                .map(|text| parse_document(text, "filter"))
                .transpose()?
                .unwrap_or_default(),
            projection: projection
                .map(|text| parse_document(text, "projection"))
                .transpose()?,
            sort: None,
            skip: None,
            limit: checked_limit(limit)?,
        })
    }

    /// From a parsed `db.<collection>.find(…).sort().skip().limit()`.
    pub fn from_find(find: &Find<'_>) -> Result<Self, DatabaseError> {
        Ok(Self {
            sort: find
                .sort
                .map(|text| parse_document(text, "sort"))
                .transpose()?,
            skip: find.skip,
            ..Self::from_json(find.filter, find.projection, find.limit)?
        })
    }

    pub fn options(&self) -> FindOptions {
        let mut options = FindOptions::default();
        options.projection = self.projection.clone();
        options.sort = self.sort.clone();
        options.skip = self.skip;
        options.limit = self.limit;
        // The server stops a find that runs past the query timeout itself
        options.max_time = crate::server_time_limit();
        options
    }

    /// The table for the documents this plan returned.
    pub fn table(&self, documents: &[Document]) -> StructuredQueryResult {
        self.table_with_notes(documents, &mut crate::CellNotes::default())
    }

    /// [`FindPlan::table`] that also notes, for `-o json|jsonl|csv` and
    /// Python, the cells whose display text is a decoration of a value and the
    /// fields a document does not have.
    pub fn table_with_notes(
        &self,
        documents: &[Document],
        notes: &mut crate::CellNotes,
    ) -> StructuredQueryResult {
        let columns = ColumnPlan::of(self.projection.as_ref()).columns(documents);
        let rows = documents
            .iter()
            .enumerate()
            .map(|(row, document)| {
                columns
                    .iter()
                    .enumerate()
                    .map(|(column, name)| {
                        let value = resolve(document, name);
                        let cell = crate::bson_cell(name, value.as_deref());
                        notes.note(row, column, &cell);
                        cell.display
                    })
                    .collect()
            })
            .collect();
        StructuredQueryResult { columns, rows }
    }
}

/// Which columns a result has.
#[derive(Debug, PartialEq)]
enum ColumnPlan {
    /// No projection, or one that only excludes: whatever the returned
    /// documents have.
    Union,
    /// An inclusion projection: the requested fields, in the order asked, with
    /// `_id` first unless it was named elsewhere or excluded.
    Included { fields: Vec<String>, id_first: bool },
}

impl ColumnPlan {
    fn of(projection: Option<&Document>) -> Self {
        let Some(projection) = projection else {
            return Self::Union;
        };
        let mut fields = Vec::new();
        let mut id_named = false;
        let mut plain_inclusion = false;
        for (name, value) in projection {
            let flag = match value {
                Bson::Int32(n) => Some(*n != 0),
                Bson::Int64(n) => Some(*n != 0),
                Bson::Double(n) => Some(*n != 0.0),
                Bson::Boolean(b) => Some(*b),
                _ => None, // an expression or operator: returns a computed field
            };
            if name == "_id" {
                id_named = true;
            }
            // `{"items.$": 1}` returns the matched array element in `items`
            let column = name.strip_suffix(".$").unwrap_or(name).to_string();
            match flag {
                Some(true) => {
                    plain_inclusion = true;
                    fields.push(column);
                }
                Some(false) => {}
                None => fields.push(column),
            }
        }
        if !plain_inclusion {
            return Self::Union;
        }
        Self::Included {
            fields,
            id_first: !id_named,
        }
    }

    fn columns(&self, documents: &[Document]) -> Vec<String> {
        match self {
            Self::Union => documents
                .iter()
                .flat_map(|document| document.keys().cloned())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect(),
            Self::Included { fields, id_first } => {
                let has_id = documents.is_empty()
                    || documents
                        .iter()
                        .any(|document| document.contains_key("_id"));
                let mut columns = Vec::with_capacity(fields.len() + 1);
                if *id_first && has_id {
                    columns.push("_id".to_string());
                }
                columns.extend(fields.iter().cloned());
                columns
            }
        }
    }
}

/// The value a column names: an exact key first, else a dotted path through
/// nested documents. Through an array the path is resolved in every element,
/// so `a.b` over `a: [{b: 1}, {c: 2}]` is `[1, null]` and no element is lost.
fn resolve<'a>(document: &'a Document, path: &str) -> Option<Cow<'a, Bson>> {
    if let Some(value) = document.get(path) {
        return Some(Cow::Borrowed(value));
    }
    path.match_indices('.').find_map(|(dot, _)| {
        let value = document.get(&path[..dot])?;
        resolve_in(value, &path[dot + 1..])
    })
}

fn resolve_in<'a>(value: &'a Bson, path: &str) -> Option<Cow<'a, Bson>> {
    match value {
        Bson::Document(document) => resolve(document, path),
        Bson::Array(items) => {
            let resolved: Vec<Option<Cow<'a, Bson>>> =
                items.iter().map(|item| resolve_in(item, path)).collect();
            if resolved.iter().all(Option::is_none) {
                return None;
            }
            Some(Cow::Owned(Bson::Array(
                resolved
                    .into_iter()
                    .map(|item| item.map_or(Bson::Null, Cow::into_owned))
                    .collect(),
            )))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bson::doc;
    use dbcrust_core::mongodb_command::{MongoCommand, parse};
    use rstest::rstest;

    fn plan(command: &str) -> FindPlan {
        match parse(command).unwrap() {
            MongoCommand::Find(find) => FindPlan::from_find(&find).unwrap(),
            other => panic!("not a find: {other:?}"),
        }
    }

    #[test]
    fn options_carry_sort_in_text_order_skip_limit_and_projection() {
        let plan = plan(
            r#"db.orders.find({"status": "open"}, {"total": 1}).sort({"z": -1, "a": 1}).skip(5).limit(20)"#,
        );
        assert_eq!(plan.filter, doc! { "status": "open" });
        let options = plan.options();
        assert_eq!(options.projection, Some(doc! { "total": 1 }));
        let sort = options.sort.unwrap();
        assert_eq!(sort.keys().collect::<Vec<_>>(), ["z", "a"]);
        // Key order is the sort order; MongoDB takes either integer width.
        let directions: Vec<_> = sort
            .values()
            .map(|v| v.as_i64().or_else(|| v.as_i32().map(i64::from)).unwrap())
            .collect();
        assert_eq!(directions, [-1, 1]);
        assert_eq!(options.skip, Some(5));
        assert_eq!(options.limit, Some(20));
    }

    #[test]
    fn a_bare_find_has_no_limit_of_its_own() {
        let plan = plan("db.orders.find()");
        assert_eq!(plan, FindPlan::everything());
        // the automatic row limit (--max-rows) is added to the text by the
        // front end, like for every other engine; no hidden 100 here
        assert_eq!(plan.options().limit, None);
        assert_eq!(plan.options().sort, None);
    }

    #[rstest]
    #[case(Some(0))]
    #[case(Some(-3))]
    fn a_non_positive_limit_is_rejected_not_unlimited(#[case] limit: Option<i64>) {
        assert!(FindPlan::from_json(None, None, limit).is_err());
    }

    #[test]
    fn a_positional_projection_is_the_array_column() {
        let plan = plan(r#"db.orders.find({"items": 2}, {"items.$": 1})"#);
        let table = plan.table(&[doc! { "_id": 1, "items": [2] }]);
        assert_eq!(table.columns, vec!["_id", "items"]);
        assert_eq!(table.rows[0][1].as_deref(), Some("[2] (1)"));
    }

    fn sql_plan(sql: &str) -> (FindPlan, MongoSelect) {
        let select = dbcrust_core::mongodb_sql::translate(sql).unwrap();
        (FindPlan::from_select(&select).unwrap(), select)
    }

    #[test]
    fn a_select_becomes_one_set_of_find_options() {
        let (plan, select) = sql_plan(
            "SELECT name, age FROM users WHERE age BETWEEN 18 AND 30 AND role IN ('a', 'b') \
             ORDER BY age DESC, name LIMIT 5 OFFSET 10",
        );
        assert_eq!(select.collection, "users");
        assert_eq!(
            plan.filter,
            doc! { "$and": [
                { "age": { "$gte": 18, "$lte": 30 } },
                { "role": { "$in": ["a", "b"] } },
            ] }
        );
        let options = plan.options();
        assert_eq!(options.limit, Some(5));
        assert_eq!(options.skip, Some(10));
        assert_eq!(
            options.projection,
            Some(doc! { "name": 1, "age": 1, "_id": 0 })
        );
        let sort = options.sort.unwrap();
        assert_eq!(sort.keys().collect::<Vec<_>>(), ["age", "name"]);
        assert_eq!(
            sort.values()
                .map(|v| v.as_i64().or_else(|| v.as_i32().map(i64::from)).unwrap())
                .collect::<Vec<_>>(),
            [-1, 1]
        );
    }

    #[test]
    fn a_select_without_limit_has_no_limit_of_its_own() {
        let (plan, _) = sql_plan("SELECT * FROM users");
        assert_eq!(plan, FindPlan::everything());
        assert_eq!(plan.options().limit, None);
    }

    #[test]
    fn selected_columns_are_the_result_columns() {
        let (plan, _) = sql_plan("SELECT age, name FROM users");
        let documents = vec![doc! { "age": 3, "name": "Ada", "extra": true }];
        let table = plan.table(&documents);
        // exactly what was selected, in that order, and no `_id`
        assert_eq!(table.columns, ["age", "name"]);
        assert_eq!(table.rows, vec![row(&["3", "Ada"])]);
        // …and the headers survive an empty result (LIMIT 0 is answered this way)
        assert_eq!(plan.table(&[]).columns, ["age", "name"]);
    }

    #[test]
    fn selecting_id_keeps_it_first_where_asked() {
        let (plan, _) = sql_plan("SELECT name, _id FROM users");
        let table = plan.table(&[doc! { "_id": 7, "name": "x" }]);
        assert_eq!(table.columns, ["name", "_id"]);
    }

    #[test]
    fn limit_zero_is_flagged_for_the_caller_and_never_unlimited() {
        let (plan, select) = sql_plan("SELECT * FROM users LIMIT 0");
        assert_eq!(select.limit, Some(0));
        assert_eq!(plan.limit, Some(1), "the plan must not carry limit(0)");
    }

    #[test]
    fn bad_json_names_what_is_wrong() {
        let error = FindPlan::from_json(Some("{"), None, None).unwrap_err();
        assert!(error.to_string().contains("filter"), "{error}");
        let error = FindPlan::from_json(None, Some("[1]"), None).unwrap_err();
        assert!(error.to_string().contains("projection"), "{error}");
    }

    fn table(projection: Option<&str>, documents: &[Document]) -> StructuredQueryResult {
        FindPlan::from_json(None, projection, None)
            .unwrap()
            .table(documents)
    }

    fn row(values: &[&str]) -> Vec<Option<String>> {
        values.iter().map(|v| Some(v.to_string())).collect()
    }

    #[test]
    fn columns_are_the_union_over_every_returned_document() {
        // A field that only the last document has is still a column (the old
        // sampler looked at the first ten documents only).
        let mut documents: Vec<Document> = (0..12).map(|i| doc! { "n": i }).collect();
        documents.push(doc! { "n": 12, "late": "x" });
        let result = table(None, &documents);
        assert_eq!(result.columns, ["late", "n"]);
        assert_eq!(result.rows[0], vec![Some(String::new()), Some("0".into())]);
        assert_eq!(result.rows[12], row(&["x", "12"]));
    }

    #[test]
    fn inclusion_projection_keeps_requested_order_and_prepends_id() {
        let documents = vec![doc! { "_id": 1, "b": "two", "a": "one" }];
        let result = table(Some(r#"{"b": 1, "a": 1}"#), &documents);
        assert_eq!(result.columns, ["_id", "b", "a"]);
        assert_eq!(result.rows, vec![row(&["1", "two", "one"])]);
    }

    #[test]
    fn id_named_in_the_projection_keeps_its_position() {
        let documents = vec![doc! { "_id": 1, "b": 2 }];
        let result = table(Some(r#"{"b": 1, "_id": 1}"#), &documents);
        assert_eq!(result.columns, ["b", "_id"]);
    }

    #[test]
    fn excluded_id_is_not_a_column() {
        let documents = vec![doc! { "b": 2 }];
        let result = table(Some(r#"{"b": 1, "_id": 0}"#), &documents);
        assert_eq!(result.columns, ["b"]);
        assert_eq!(result.rows, vec![row(&["2"])]);
    }

    #[test]
    fn exclusion_projection_uses_the_union() {
        let documents = vec![doc! { "_id": 1, "a": 1 }, doc! { "_id": 2, "c": 3 }];
        let result = table(Some(r#"{"b": 0}"#), &documents);
        assert_eq!(result.columns, ["_id", "a", "c"]);
    }

    #[test]
    fn zero_rows_keep_the_requested_headers() {
        let result = table(Some(r#"{"name": 1, "age": 1}"#), &[]);
        assert_eq!(result.columns, ["_id", "name", "age"]);
        assert!(result.rows.is_empty());
        assert!(table(None, &[]).columns.is_empty());
    }

    #[test]
    fn projected_field_missing_from_a_document_is_empty_not_null() {
        let documents = vec![
            doc! { "_id": 1, "a": 1 },
            doc! { "_id": 2, "a": Bson::Null },
            doc! { "_id": 3 },
        ];
        let result = table(Some(r#"{"a": 1}"#), &documents);
        assert_eq!(result.columns, ["_id", "a"]);
        assert_eq!(result.rows[0][1], Some("1".to_string()));
        assert_eq!(result.rows[1][1], None, "BSON null is SQL NULL");
        assert_eq!(result.rows[2][1], Some(String::new()), "absent is empty");
    }

    #[test]
    fn dotted_projection_reads_the_nested_value() {
        let documents = vec![
            doc! { "_id": 1, "profile": { "city": "Lyon", "zip": "69" } },
            doc! { "_id": 2, "profile": { "zip": "75" } },
            doc! { "_id": 3, "profile": "n/a" },
        ];
        let result = table(Some(r#"{"profile.city": 1}"#), &documents);
        assert_eq!(result.columns, ["_id", "profile.city"]);
        assert_eq!(result.rows[0][1], Some("Lyon".to_string()));
        assert_eq!(result.rows[1][1], Some(String::new()));
        assert_eq!(result.rows[2][1], Some(String::new()));
    }

    #[test]
    fn extended_json_in_a_filter_becomes_typed_bson() {
        // The AI prompt tells the model to write {"$oid": ...} / {"$date": ...}
        let plan = FindPlan::from_json(
            Some(r#"{"_id": {"$oid": "507f1f77bcf86cd799439011"}, "at": {"$gt": {"$date": "2024-01-01T00:00:00Z"}}}"#),
            None,
            None,
        )
        .unwrap();
        assert!(matches!(plan.filter.get("_id"), Some(Bson::ObjectId(_))));
        let at = plan.filter.get_document("at").unwrap();
        assert!(matches!(at.get("$gt"), Some(Bson::DateTime(_))), "{at:?}");
    }

    #[test]
    fn exact_dotted_key_wins_over_the_path() {
        let document = doc! { "a.b": 1, "a": { "b": 2 } };
        assert_eq!(resolve(&document, "a.b").as_deref(), Some(&Bson::Int32(1)));
    }

    #[test]
    fn dotted_path_through_an_array_keeps_every_element() {
        let document = doc! { "items": [ { "sku": "x" }, { "qty": 2 }, { "sku": "z" } ] };
        assert_eq!(
            resolve(&document, "items.sku").as_deref(),
            Some(&Bson::Array(vec![
                Bson::String("x".into()),
                Bson::Null,
                Bson::String("z".into())
            ]))
        );
        assert_eq!(resolve(&document, "items.nope"), None);
        let documents = vec![document];
        let result = table(Some(r#"{"items.sku": 1, "_id": 0}"#), &documents);
        assert_eq!(result.rows, vec![row(&["[x, null, z] (3)"])]);
    }

    /// The server stops a find that runs past the query timeout (maxTimeMS):
    /// the statement does not keep running after dbcrust gave up on it.
    #[test]
    fn a_find_carries_the_query_timeout_as_max_time() {
        let _turn = crate::TIMEOUT_TESTS
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        dbcrust_core::database::set_query_timeout_seconds(7);
        let with_limit = plan("db.orders.find()").options().max_time;
        dbcrust_core::database::set_query_timeout_seconds(0);
        let without = plan("db.orders.find()").options().max_time;
        dbcrust_core::database::set_query_timeout_seconds(30);
        assert_eq!(with_limit, Some(std::time::Duration::from_secs(7)));
        assert_eq!(without, None);
    }
}
