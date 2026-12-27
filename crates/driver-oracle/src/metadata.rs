//! Catalog browsing: `\dt`, `\d`, `\l` and completion, from the `ALL_*` views.
//!
//! Only schemas that Oracle does not maintain itself are listed (plus the
//! current one). The names the user typed arrive folded as Oracle folds them
//! (`metadata_table_parts`), and are looked up as given first, then
//! upper-cased for callers that lost the difference. Names only ever travel as
//! bound parameters.

use crate::backend::Cells;
use crate::conn::Session;
use async_trait::async_trait;
use dbcrust_core::database::{DatabaseError, MetadataProvider};
use dbcrust_core::model::{
    CheckConstraintInfo, ColumnInfo, ForeignKeyInfo, IndexInfo, ReferencedByInfo, TableDetails,
};
use std::sync::Arc;

/// Owners whose objects are listed: ordinary users and the current schema.
const LISTED_OWNERS: &str = "(SELECT username FROM all_users WHERE oracle_maintained = 'N' \
                             UNION SELECT SYS_CONTEXT('USERENV','CURRENT_SCHEMA') FROM dual)";

/// Recycle bin, index-organised overflow and materialized view log tables.
const HIDDEN_TABLES: &str = "table_name NOT LIKE 'BIN$%' \
                             AND table_name NOT LIKE 'SYS\\_IOT\\_OVER\\_%' ESCAPE '\\' \
                             AND table_name NOT LIKE 'MLOG$\\_%' ESCAPE '\\'";

fn cell(row: &Cells, index: usize) -> String {
    row.get(index).cloned().flatten().unwrap_or_default()
}

/// `name`, and its upper-case form when that differs.
fn spellings(name: &str) -> Vec<String> {
    let upper = name.to_uppercase();
    if upper == name {
        vec![upper]
    } else {
        vec![name.to_string(), upper]
    }
}

/// A part of a listed `schema.table` name: quoted when it holds a dot or a
/// lower-case letter, which unquoted would be folded to another name.
fn part(name: &str) -> String {
    if name.contains('.') || name != name.to_uppercase() {
        format!("\"{name}\"")
    } else {
        name.to_string()
    }
}

/// The name as `\dt` lists it: bare in the current schema.
pub(crate) fn listed_name(owner: &str, name: &str, current: &str) -> String {
    if owner == current {
        part(name)
    } else {
        format!("{}.{}", part(owner), part(name))
    }
}

/// A column type as DDL writes it, from `ALL_TAB_COLUMNS`.
pub(crate) fn column_type(
    data_type: &str,
    length: &str,
    precision: &str,
    scale: &str,
    char_length: &str,
    char_used: &str,
) -> String {
    match data_type {
        "NUMBER" => match (precision, scale) {
            ("", "") => "NUMBER".to_string(),
            ("", scale) => format!("NUMBER(*,{scale})"),
            (precision, "" | "0") => format!("NUMBER({precision})"),
            (precision, scale) => format!("NUMBER({precision},{scale})"),
        },
        "FLOAT" if !precision.is_empty() => format!("FLOAT({precision})"),
        "VARCHAR2" | "CHAR" if char_used == "C" => format!("{data_type}({char_length} CHAR)"),
        "VARCHAR2" | "CHAR" | "RAW" => format!("{data_type}({length})"),
        "NVARCHAR2" | "NCHAR" => format!("{data_type}({char_length})"),
        other => other.to_string(),
    }
}

/// A constraint and its columns, in order.
struct Constraint {
    name: String,
    kind: String,
    columns: Vec<String>,
    condition: String,
    index: String,
    delete_rule: String,
    referenced_owner: String,
    referenced_name: String,
    /// The primary or unique key a foreign key points at, in the same owner.
    referenced_key: String,
}

/// Whether a check constraint only says that a column is `NOT NULL`, which the
/// column already shows.
fn only_says_not_null(condition: &str) -> bool {
    condition
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix("\" IS NOT NULL"))
        .is_some_and(|column| !column.contains('"'))
}

pub struct OracleMetadataProvider {
    session: Arc<Session>,
}

impl OracleMetadataProvider {
    pub(crate) fn new(session: Arc<Session>) -> Self {
        Self { session }
    }

    /// First column of every row, NULLs dropped.
    async fn names(&self, sql: &str, params: &[&str]) -> Result<Vec<String>, DatabaseError> {
        Ok(self
            .session
            .query(sql, params)
            .await?
            .into_iter()
            .filter_map(|row| row.into_iter().next().flatten())
            .collect())
    }

    async fn object_type(&self, owner: &str, name: &str) -> Result<Option<String>, DatabaseError> {
        Ok(self
            .names(
                "SELECT object_type FROM all_objects \
                 WHERE owner = :1 AND object_name = :2 \
                   AND object_type IN ('TABLE', 'VIEW', 'MATERIALIZED VIEW', 'SYNONYM') \
                 ORDER BY CASE object_type WHEN 'TABLE' THEN 1 WHEN 'SYNONYM' THEN 3 ELSE 2 END",
                &[owner, name],
            )
            .await?
            .into_iter()
            .next())
    }

    /// The owner and name of the table or view `table` means, through one
    /// synonym.
    async fn resolve(
        &self,
        table: &str,
        schema: Option<&str>,
    ) -> Result<(String, String), DatabaseError> {
        let owners = match schema {
            Some(schema) => spellings(schema),
            None => vec![self.session.current_schema(), "PUBLIC".to_string()],
        };
        for owner in &owners {
            for name in spellings(table) {
                let Some(kind) = self.object_type(owner, &name).await? else {
                    continue;
                };
                if kind != "SYNONYM" {
                    return Ok((owner.clone(), name));
                }
                let target = self
                    .session
                    .query(
                        "SELECT table_owner, table_name, db_link FROM all_synonyms \
                         WHERE owner = :1 AND synonym_name = :2",
                        &[owner, &name],
                    )
                    .await?;
                let Some(row) = target.first() else {
                    continue;
                };
                let (owner, name, link) = (cell(row, 0), cell(row, 1), cell(row, 2));
                if !link.is_empty() {
                    return Err(DatabaseError::QueryError(format!(
                        "'{table}' is a synonym for an object behind the database link {link}"
                    )));
                }
                return Ok((owner, name));
            }
        }
        Err(DatabaseError::QueryError(format!(
            "Table '{table}' does not exist"
        )))
    }

    /// The constraints of one table, or with `referencing` the foreign keys
    /// of other tables that point to it.
    async fn constraints(
        &self,
        owner: &str,
        table: &str,
        referencing: bool,
    ) -> Result<Vec<(String, String, Constraint)>, DatabaseError> {
        let filter = if referencing {
            "r.owner = :1 AND r.table_name = :2 AND c.constraint_type = 'R'"
        } else {
            "c.owner = :1 AND c.table_name = :2 AND c.constraint_type IN ('P', 'U', 'R', 'C')"
        };
        // `search_condition` is a LONG column: it can be selected, not used
        let sql = format!(
            "SELECT c.owner, c.table_name, c.constraint_name, c.constraint_type, \
                    cc.column_name, c.index_name, c.delete_rule, r.owner, r.table_name, \
                    c.r_constraint_name, c.search_condition \
             FROM all_constraints c \
             LEFT JOIN all_cons_columns cc \
               ON cc.owner = c.owner AND cc.constraint_name = c.constraint_name \
              AND cc.table_name = c.table_name \
             LEFT JOIN all_constraints r \
               ON r.owner = c.r_owner AND r.constraint_name = c.r_constraint_name \
             WHERE {filter} \
             ORDER BY c.owner, c.table_name, c.constraint_type, c.constraint_name, cc.position"
        );
        let rows = self.session.query(&sql, &[owner, table]).await?;
        let mut found: Vec<(String, String, Constraint)> = Vec::new();
        for row in &rows {
            let (owner, table, name) = (cell(row, 0), cell(row, 1), cell(row, 2));
            let column = cell(row, 4);
            match found.last_mut() {
                Some((last_owner, last_table, last))
                    if *last_owner == owner && *last_table == table && last.name == name =>
                {
                    last.columns.push(column);
                }
                _ => found.push((
                    owner,
                    table,
                    Constraint {
                        name,
                        kind: cell(row, 3),
                        columns: vec![column],
                        index: cell(row, 5),
                        delete_rule: cell(row, 6),
                        referenced_owner: cell(row, 7),
                        referenced_name: cell(row, 8),
                        referenced_key: cell(row, 9),
                        condition: cell(row, 10),
                    },
                )),
            }
        }
        Ok(found)
    }

    /// `FOREIGN KEY (a) REFERENCES OWNER.T(x) ON DELETE CASCADE`.
    async fn foreign_key_definition(&self, key: &Constraint) -> Result<String, DatabaseError> {
        // the referenced key by owner and name: a foreign key's own name can
        // exist in several schemas
        let referenced = self
            .names(
                "SELECT column_name FROM all_cons_columns \
                 WHERE owner = :1 AND constraint_name = :2 ORDER BY position",
                &[&key.referenced_owner, &key.referenced_key],
            )
            .await?;
        let mut definition = format!(
            "FOREIGN KEY ({}) REFERENCES {}({})",
            key.columns.join(", "),
            listed_name(
                &key.referenced_owner,
                &key.referenced_name,
                &self.session.current_schema()
            ),
            referenced.join(", ")
        );
        if !matches!(key.delete_rule.as_str(), "" | "NO ACTION") {
            definition.push_str(" ON DELETE ");
            definition.push_str(&key.delete_rule);
        }
        Ok(definition)
    }

    async fn columns(&self, owner: &str, table: &str) -> Result<Vec<ColumnInfo>, DatabaseError> {
        // `data_default` is a LONG column: it can be selected, not used
        let rows = self
            .session
            .query(
                "SELECT column_name, data_type, data_length, data_precision, data_scale, \
                        char_length, char_used, nullable, data_default \
                 FROM all_tab_columns WHERE owner = :1 AND table_name = :2 \
                 ORDER BY column_id",
                &[owner, table],
            )
            .await?;
        Ok(rows
            .iter()
            .map(|row| ColumnInfo {
                name: cell(row, 0),
                data_type: column_type(
                    &cell(row, 1),
                    &cell(row, 2),
                    &cell(row, 3),
                    &cell(row, 4),
                    &cell(row, 5),
                    &cell(row, 6),
                ),
                collation: String::new(),
                nullable: cell(row, 7) != "N",
                default_value: Some(cell(row, 8).trim().to_string())
                    .filter(|default| !default.is_empty()),
                enum_values: None,
            })
            .collect())
    }

    async fn indexes(&self, owner: &str, table: &str) -> Result<Vec<IndexInfo>, DatabaseError> {
        // `column_expression` is a LONG column: a function-based or descending
        // index shows it instead of the hidden column's name
        let rows = self
            .session
            .query(
                "SELECT i.index_name, i.index_type, i.uniqueness, ic.column_name, ic.descend, \
                        ie.column_expression \
                 FROM all_indexes i \
                 JOIN all_ind_columns ic \
                   ON ic.index_owner = i.owner AND ic.index_name = i.index_name \
                 LEFT JOIN all_ind_expressions ie \
                   ON ie.index_owner = i.owner AND ie.index_name = i.index_name \
                  AND ie.column_position = ic.column_position \
                 WHERE i.table_owner = :1 AND i.table_name = :2 \
                 ORDER BY i.index_name, ic.column_position",
                &[owner, table],
            )
            .await?;
        let mut indexes: Vec<(IndexInfo, Vec<String>)> = Vec::new();
        for row in &rows {
            let name = cell(row, 0);
            let expression = cell(row, 5);
            let mut column = if expression.is_empty() {
                cell(row, 3)
            } else {
                expression.trim_matches('"').to_string()
            };
            if cell(row, 4) == "DESC" {
                column.push_str(" DESC");
            }
            match indexes.last_mut() {
                Some((index, columns)) if index.name == name => columns.push(column),
                _ => indexes.push((
                    IndexInfo {
                        name,
                        index_type: cell(row, 1).to_lowercase(),
                        is_primary: false,
                        is_unique: cell(row, 2) == "UNIQUE",
                        predicate: None,
                        definition: String::new(),
                        constraint_def: None,
                    },
                    vec![column],
                )),
            }
        }
        Ok(indexes
            .into_iter()
            .map(|(mut index, columns)| {
                index.definition = format!("({})", columns.join(", "));
                index
            })
            .collect())
    }
}

#[async_trait]
impl MetadataProvider for OracleMetadataProvider {
    async fn get_schemas(&self) -> Result<Vec<String>, DatabaseError> {
        self.names(
            &format!("SELECT username FROM all_users WHERE username IN {LISTED_OWNERS} ORDER BY 1"),
            &[],
        )
        .await
    }

    async fn get_tables(&self, schema: Option<&str>) -> Result<Vec<String>, DatabaseError> {
        match schema {
            Some(schema) => {
                // as typed if such a schema exists, else as Oracle folds it
                for owner in spellings(schema) {
                    let tables = self
                        .names(
                            &format!(
                                "SELECT table_name FROM all_tables \
                                 WHERE owner = :1 AND {HIDDEN_TABLES} \
                                 UNION SELECT view_name FROM all_views WHERE owner = :2 \
                                 ORDER BY 1"
                            ),
                            &[&owner, &owner],
                        )
                        .await?;
                    if !tables.is_empty() {
                        return Ok(tables);
                    }
                }
                Ok(Vec::new())
            }
            None => {
                let current = self.session.current_schema();
                let rows = self
                    .session
                    .query(
                        &format!(
                            "SELECT owner, table_name FROM all_tables \
                             WHERE owner IN {LISTED_OWNERS} AND {HIDDEN_TABLES} \
                             UNION SELECT owner, view_name FROM all_views \
                             WHERE owner IN {LISTED_OWNERS} \
                             ORDER BY 1, 2"
                        ),
                        &[],
                    )
                    .await?;
                Ok(rows
                    .iter()
                    .map(|row| listed_name(&cell(row, 0), &cell(row, 1), &current))
                    .collect())
            }
        }
    }

    async fn get_columns(
        &self,
        table: &str,
        schema: Option<&str>,
    ) -> Result<Vec<String>, DatabaseError> {
        let (owner, table) = self.resolve(table, schema).await?;
        self.names(
            "SELECT column_name FROM all_tab_columns \
             WHERE owner = :1 AND table_name = :2 ORDER BY column_id",
            &[&owner, &table],
        )
        .await
    }

    async fn get_functions(&self, schema: Option<&str>) -> Result<Vec<String>, DatabaseError> {
        let owners = match schema {
            Some(schema) => spellings(schema),
            None => vec![self.session.current_schema()],
        };
        for owner in owners {
            let functions = self
                .names(
                    "SELECT DISTINCT object_name FROM all_objects \
                     WHERE owner = :1 AND object_type IN ('FUNCTION', 'PROCEDURE', 'PACKAGE') \
                     ORDER BY 1",
                    &[&owner],
                )
                .await?;
            if !functions.is_empty() {
                return Ok(functions);
            }
        }
        Ok(Vec::new())
    }

    async fn get_table_details(
        &self,
        table: &str,
        schema: Option<&str>,
    ) -> Result<TableDetails, DatabaseError> {
        let (owner, table) = self.resolve(table, schema).await?;
        let columns = self.columns(&owner, &table).await?;
        let mut indexes = self.indexes(&owner, &table).await?;
        let mut check_constraints = Vec::new();
        let mut foreign_keys = Vec::new();
        for (_, _, constraint) in self.constraints(&owner, &table, false).await? {
            let list = constraint.columns.join(", ");
            match constraint.kind.as_str() {
                "P" | "U" => {
                    let primary = constraint.kind == "P";
                    let kind = if primary { "PRIMARY KEY" } else { "UNIQUE" };
                    let definition = format!("{kind} ({list})");
                    if let Some(index) = indexes
                        .iter_mut()
                        .find(|index| index.name == constraint.index)
                    {
                        index.is_primary = primary;
                        index.is_unique = true;
                        index.constraint_def = Some(definition);
                    } else {
                        // a constraint enforced by a disabled or shared index
                        indexes.push(IndexInfo {
                            name: constraint.name.clone(),
                            index_type: "normal".to_string(),
                            is_primary: primary,
                            is_unique: true,
                            predicate: None,
                            definition: format!("({list})"),
                            constraint_def: Some(definition),
                        });
                    }
                }
                "R" => foreign_keys.push(ForeignKeyInfo {
                    definition: self.foreign_key_definition(&constraint).await?,
                    name: constraint.name,
                }),
                // NOT NULL is a check constraint too: the column says it
                "C" if !(constraint.name.starts_with("SYS_C")
                    && only_says_not_null(&constraint.condition)) =>
                {
                    check_constraints.push(CheckConstraintInfo {
                        definition: constraint.condition,
                        name: constraint.name,
                    });
                }
                _ => {}
            }
        }

        let mut referenced_by = Vec::new();
        for (from_owner, from_table, constraint) in self.constraints(&owner, &table, true).await? {
            referenced_by.push(ReferencedByInfo {
                definition: self.foreign_key_definition(&constraint).await?,
                schema: from_owner,
                table: from_table,
                constraint_name: constraint.name,
            });
        }

        Ok(TableDetails {
            full_name: format!("{owner}.{table}"),
            name: table,
            schema: owner,
            columns,
            indexes,
            check_constraints,
            foreign_keys,
            referenced_by,
            nested_field_details: std::collections::HashMap::new(),
        })
    }

    fn supports_explain(&self) -> bool {
        false
    }

    fn default_schema(&self) -> Option<String> {
        Some(self.session.current_schema()).filter(|schema| !schema.is_empty())
    }
}
