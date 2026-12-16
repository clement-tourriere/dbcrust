//! The SQL `SELECT` subset DBCrust runs against MongoDB.
//!
//! `SELECT` text is parsed with the workspace SQL parser (`sqlparser`,
//! `GenericDialect`) and mapped to one `find`. This module is the single
//! judge: the MongoDB driver runs exactly the [`MongoSelect`] that
//! [`translate`] returns, and anything outside the subset is an error before
//! any I/O. A query is never approximated: a clause that would be ignored
//! (`GROUP BY`, `JOIN`, an alias, a function, `DISTINCT`, …) is rejected
//! instead of silently running a different query.
//!
//! ```text
//! SELECT * | field [, field …]
//! FROM collection                       (a dotted name is one collection: events.archive)
//! [WHERE condition]
//! [ORDER BY field [ASC | DESC] [, …]]
//! [LIMIT n] [OFFSET m]
//! ```
//!
//! Conditions combine with `AND`, `OR`, `NOT` and parentheses over
//! `field <op> literal` (`=  !=  <>  <  <=  >  >=`), `IN (…)`, `NOT IN (…)`,
//! `BETWEEN a AND b`, `IS [NOT] NULL`, `LIKE` / `ILIKE` (whole-value,
//! case-insensitive) and the regex operators `~  ~*  !~  !~*`. Literals are
//! numbers, `'strings'` and `true`/`false`; a quoted string stays a string
//! (`'25'` is not 25), except `_id = '<24 hex digits>'` which is an ObjectId.
//! A field is an identifier or a dotted path into nested documents, and may
//! not start with `$` (that would be a query operator, e.g. `$where`).
//!
//! Without `LIMIT` a query has no limit of its own (the automatic row limit of
//! the front end, `--max-rows`, is added to the text like for every other
//! engine). `LIMIT 0` returns no rows (MongoDB itself would treat a limit of
//! 0 as "no limit", so the driver answers it without asking).

use serde_json::{Map, Value as Json, json};
use sqlparser::ast::{
    BinaryOperator, Expr, GroupByExpr, LimitClause, ObjectNamePart, OrderByKind, Query, Select,
    SelectItem, SetExpr, Statement, TableFactor, UnaryOperator, Value,
};
use sqlparser::dialect::GenericDialect;
use sqlparser::keywords::Keyword;
use sqlparser::parser::Parser;
use sqlparser::tokenizer::{Token, Tokenizer};
use std::fmt;

/// Why a `SELECT` is not (or cannot be) run against MongoDB.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MongoSqlError(String);

impl MongoSqlError {
    fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl fmt::Display for MongoSqlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for MongoSqlError {}

type Result<T> = std::result::Result<T, MongoSqlError>;

/// One `find`, as JSON texts the driver decodes to BSON (key order preserved).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MongoSelect {
    pub collection: String,
    /// JSON object; `None` means every document.
    pub filter: Option<String>,
    /// JSON object of `field: 1` (plus `_id: 0` when `_id` is not selected);
    /// `None` for `SELECT *`.
    pub projection: Option<String>,
    /// JSON object of `field: 1 | -1`, in `ORDER BY` order.
    pub sort: Option<String>,
    pub skip: Option<u64>,
    /// `LIMIT n` as written (`Some(0)` is possible); `None` = the default.
    pub limit: Option<u64>,
    /// `SELECT count(*)`: one row holding the number of documents the filter
    /// matches (no projection, sort, skip or limit).
    pub count: bool,
}

/// Translate one `SELECT` statement.
pub fn translate(sql: &str) -> Result<MongoSelect> {
    let mut statements = Parser::parse_sql(&GenericDialect {}, sql).map_err(|e| {
        let hint = if has_unquoted_odd_name(sql) {
            "; a collection or field name with `-` or starting with a digit needs double \
             quotes, e.g. FROM \"my-coll\""
        } else {
            ""
        };
        MongoSqlError::new(format!("cannot parse the SELECT: {e}{hint}"))
    })?;
    let statement = match statements.len() {
        1 => statements.remove(0),
        0 => return Err(MongoSqlError::new("empty statement")),
        _ => {
            return Err(MongoSqlError::new(
                "one statement at a time: a second statement is not supported",
            ));
        }
    };
    let Statement::Query(query) = statement else {
        return Err(MongoSqlError::new("only SELECT is supported"));
    };
    // The parser reads `LIMIT ALL` as "no limit clause": say no instead of
    // quietly applying the default limit.
    if has_limit_all(sql) {
        return unsupported("LIMIT ALL");
    }
    translate_query(&query)
}

fn has_limit_all(sql: &str) -> bool {
    let Ok(tokens) = Tokenizer::new(&GenericDialect {}, sql).tokenize() else {
        return false;
    };
    let words = tokens.iter().filter_map(|token| match token {
        Token::Word(word) if word.quote_style.is_none() => Some(word.keyword),
        Token::Whitespace(_) => None,
        _ => Some(Keyword::NoKeyword),
    });
    let mut previous = Keyword::NoKeyword;
    for word in words {
        if previous == Keyword::LIMIT && word == Keyword::ALL {
            return true;
        }
        previous = word;
    }
    false
}

/// Whether the text holds a name the parser reads as something else: a word
/// joined to the next one with `-` (`my-coll`), or a number glued to letters
/// or underscores (`2024_logs`).
fn has_unquoted_odd_name(sql: &str) -> bool {
    let Ok(tokens) = Tokenizer::new(&GenericDialect {}, sql).tokenize() else {
        return false;
    };
    tokens.windows(2).any(|pair| match pair {
        [Token::Word(word), Token::Minus] if word.quote_style.is_none() => true,
        [Token::Number(..), Token::Word(word)] if word.quote_style.is_none() => true,
        _ => false,
    })
}

/// Whether the select list is exactly `count(*)`: then the query is one count
/// of the filter's matches. Any other use of an aggregate is refused.
fn count_star(select: &Select) -> Result<bool> {
    use sqlparser::ast::{FunctionArg, FunctionArgExpr, FunctionArguments};
    let [SelectItem::UnnamedExpr(Expr::Function(function))] = select.projection.as_slice() else {
        return Ok(false);
    };
    if is_user_keyword(function) {
        return Ok(false);
    }
    let plain = function.name.0.len() == 1
        && function.name.to_string().eq_ignore_ascii_case("count")
        && function.filter.is_none()
        && function.null_treatment.is_none()
        && function.over.is_none()
        && function.within_group.is_empty()
        && matches!(function.parameters, FunctionArguments::None);
    let star = matches!(
        &function.args,
        FunctionArguments::List(list)
            if list.duplicate_treatment.is_none()
                && list.clauses.is_empty()
                && matches!(list.args.as_slice(), [FunctionArg::Unnamed(FunctionArgExpr::Wildcard)])
    );
    if plain && star {
        Ok(true)
    } else {
        Err(MongoSqlError::new(
            "only SELECT count(*) FROM <collection> [WHERE …] is supported as an aggregate; \
             for anything else use db.<collection>.aggregate([...])",
        ))
    }
}

fn unsupported<T>(what: &str) -> Result<T> {
    Err(MongoSqlError::new(format!(
        "{what} is not supported for MongoDB (supported: SELECT fields FROM collection \
         [WHERE …] [ORDER BY …] [LIMIT n] [OFFSET m], and SELECT count(*) FROM collection \
         [WHERE …]; for aggregates, grouping and joins use db.<collection>.aggregate([...]))"
    )))
}

fn translate_query(query: &Query) -> Result<MongoSelect> {
    if query.with.is_some() {
        return unsupported("WITH");
    }
    if query.fetch.is_some() {
        return unsupported("FETCH");
    }
    if !query.locks.is_empty() {
        return unsupported("FOR UPDATE / FOR SHARE");
    }
    if query.for_clause.is_some()
        || query.settings.is_some()
        || query.format_clause.is_some()
        || !query.pipe_operators.is_empty()
    {
        return unsupported("this clause");
    }
    let SetExpr::Select(select) = query.body.as_ref() else {
        return unsupported("UNION / VALUES / subqueries");
    };
    check_select(select)?;

    let collection = collection_name(select)?;
    let count_only = count_star(select)?;
    if count_only && (query.order_by.is_some() || query.limit_clause.is_some()) {
        return unsupported("ORDER BY / LIMIT / OFFSET together with count(*)");
    }
    let projection = if count_only {
        None
    } else {
        projection(select, &collection)?
    };
    let filter = select
        .selection
        .as_ref()
        .map(|expr| filter(expr, &collection).map(|value| value.to_string()))
        .transpose()?;

    let sort = match &query.order_by {
        None => None,
        Some(order_by) => {
            if order_by.interpolate.is_some() {
                return unsupported("INTERPOLATE");
            }
            let OrderByKind::Expressions(items) = &order_by.kind else {
                return unsupported("ORDER BY ALL");
            };
            let mut sort = Map::new();
            for item in items {
                if item.options.nulls_first.is_some() {
                    return unsupported("NULLS FIRST / NULLS LAST");
                }
                if item.with_fill.is_some() {
                    return unsupported("WITH FILL");
                }
                let name = field(&item.expr, "ORDER BY", &collection)?;
                let direction = if item.options.asc == Some(false) {
                    -1
                } else {
                    1
                };
                if sort.insert(name.clone(), json!(direction)).is_some() {
                    return Err(MongoSqlError::new(format!("ORDER BY names `{name}` twice")));
                }
            }
            (!sort.is_empty()).then(|| Json::Object(sort).to_string())
        }
    };

    let (limit, skip) = match &query.limit_clause {
        None => (None, None),
        Some(LimitClause::OffsetCommaLimit { .. }) => {
            return unsupported("LIMIT offset, count (write LIMIT count OFFSET offset)");
        }
        Some(LimitClause::LimitOffset {
            limit,
            offset,
            limit_by,
        }) => {
            if !limit_by.is_empty() {
                return unsupported("LIMIT … BY");
            }
            if limit.is_none() && offset.is_none() {
                return unsupported("LIMIT ALL");
            }
            (
                limit
                    .as_ref()
                    .map(|expr| count(expr, "LIMIT"))
                    .transpose()?,
                offset
                    .as_ref()
                    .map(|offset| count(&offset.value, "OFFSET"))
                    .transpose()?,
            )
        }
    };

    Ok(MongoSelect {
        collection,
        filter,
        projection,
        sort,
        skip,
        limit,
        count: count_only,
    })
}

/// Everything in a `SELECT` this subset does not read must be absent.
fn check_select(select: &Select) -> Result<()> {
    if select.distinct.is_some() {
        return unsupported("DISTINCT");
    }
    if select.top.is_some() {
        return unsupported("TOP");
    }
    if select.into.is_some() {
        return unsupported("SELECT … INTO");
    }
    if !matches!(&select.group_by, GroupByExpr::Expressions(items, modifiers) if items.is_empty() && modifiers.is_empty())
    {
        return unsupported("GROUP BY");
    }
    if select.having.is_some() {
        return unsupported("HAVING");
    }
    if select.qualify.is_some() || !select.named_window.is_empty() {
        return unsupported("window clauses");
    }
    if select.prewhere.is_some()
        || !select.lateral_views.is_empty()
        || !select.connect_by.is_empty()
        || !select.cluster_by.is_empty()
        || !select.distribute_by.is_empty()
        || !select.sort_by.is_empty()
        || select.value_table_mode.is_some()
        || select.exclude.is_some()
        || select.select_modifiers.is_some()
        || select.optimizer_hint.is_some()
    {
        return unsupported("this clause");
    }
    Ok(())
}

fn collection_name(select: &Select) -> Result<String> {
    let [from] = select.from.as_slice() else {
        return if select.from.is_empty() {
            Err(MongoSqlError::new(
                "SELECT needs a FROM <collection> clause",
            ))
        } else {
            unsupported("selecting from several collections")
        };
    };
    if !from.joins.is_empty() {
        return unsupported("JOIN");
    }
    let TableFactor::Table {
        name,
        alias,
        args,
        with_hints,
        version,
        with_ordinality,
        partitions,
        json_path,
        sample,
        index_hints,
        ..
    } = &from.relation
    else {
        return unsupported("a subquery or table function in FROM");
    };
    if alias.is_some() {
        return unsupported("a table alias");
    }
    if args.is_some()
        || !with_hints.is_empty()
        || version.is_some()
        || *with_ordinality
        || !partitions.is_empty()
        || json_path.is_some()
        || sample.is_some()
        || !index_hints.is_empty()
    {
        return unsupported("table options");
    }
    let mut parts = Vec::new();
    for part in &name.0 {
        let ObjectNamePart::Identifier(ident) = part else {
            return unsupported("this collection name");
        };
        parts.push(ident.value.as_str());
    }
    let collection = parts.join(".");
    if collection.is_empty() || collection.contains('\0') {
        return Err(MongoSqlError::new("the collection name is empty"));
    }
    Ok(collection)
}

fn projection(select: &Select, collection: &str) -> Result<Option<String>> {
    if let [SelectItem::Wildcard(options)] = select.projection.as_slice() {
        if options.opt_ilike.is_some()
            || options.opt_exclude.is_some()
            || options.opt_except.is_some()
            || options.opt_replace.is_some()
            || options.opt_rename.is_some()
        {
            return unsupported("SELECT * with EXCLUDE / EXCEPT / REPLACE / RENAME");
        }
        return Ok(None);
    }
    let mut fields: Vec<String> = Vec::new();
    for item in &select.projection {
        match item {
            SelectItem::UnnamedExpr(expr) => {
                let name = field(expr, "the select list", collection)?;
                if fields.contains(&name) {
                    return Err(MongoSqlError::new(format!("`{name}` is selected twice")));
                }
                // `a` and `a.b` cannot both be projected (MongoDB rejects the
                // path collision); say so instead of sending it.
                if let Some(other) = fields.iter().find(|other| overlaps(other, &name)) {
                    return Err(MongoSqlError::new(format!(
                        "`{name}` overlaps `{other}` in the select list"
                    )));
                }
                fields.push(name);
            }
            SelectItem::ExprWithAlias { .. } => return unsupported("a column alias (AS)"),
            SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(..) => {
                return unsupported("`*` together with other fields");
            }
        }
    }
    if fields.is_empty() {
        return Err(MongoSqlError::new("the select list is empty"));
    }
    let mut projection = Map::new();
    for name in &fields {
        projection.insert(name.clone(), json!(1));
    }
    // SQL returns what was selected; MongoDB adds `_id` unless told not to.
    if !fields.iter().any(|name| name == "_id") {
        projection.insert("_id".to_string(), json!(0));
    }
    Ok(Some(Json::Object(projection).to_string()))
}

fn overlaps(a: &str, b: &str) -> bool {
    a.strip_prefix(b).is_some_and(|rest| rest.starts_with('.'))
        || b.strip_prefix(a).is_some_and(|rest| rest.starts_with('.'))
}

/// A non-negative integer literal (`LIMIT` / `OFFSET`).
fn count(expr: &Expr, clause: &str) -> Result<u64> {
    if let Expr::Value(value) = expr
        && let Value::Number(text, _) = &value.value
        && text.bytes().all(|b| b.is_ascii_digit())
        && let Ok(n) = text.parse::<u64>()
        && i64::try_from(n).is_ok()
    {
        return Ok(n);
    }
    Err(MongoSqlError::new(format!(
        "{clause} takes a non-negative integer literal"
    )))
}

// -- fields and literals --------------------------------------------------------

/// A field path from an identifier or a dotted identifier. A path that starts
/// with the collection's own name, as in `users.name` for `FROM users`, is
/// that collection's column `name` (a field called like the collection is
/// `users.users.name`).
fn field(expr: &Expr, context: &str, collection: &str) -> Result<String> {
    let name = match expr {
        Expr::Identifier(ident) => ident.value.clone(),
        Expr::CompoundIdentifier(parts) => {
            let parts: Vec<&str> = parts.iter().map(|part| part.value.as_str()).collect();
            let qualifier: Vec<&str> = collection.split('.').collect();
            let unqualified = parts
                .strip_prefix(qualifier.as_slice())
                .filter(|rest| !rest.is_empty())
                .unwrap_or(&parts);
            unqualified.join(".")
        }
        // `user` and `current_user` are keywords the parser reads as
        // functions; as fields they are plain names.
        Expr::Function(function) if is_user_keyword(function) => function.name.to_string(),
        Expr::BinaryOp {
            left,
            op: BinaryOperator::Minus,
            right,
        } if is_field(left) && is_field(right) => {
            return Err(MongoSqlError::new(format!(
                "{context} accepts field names only; a name with `-` needs double quotes \
                 (\"my-field\"), otherwise it reads as a subtraction"
            )));
        }
        Expr::Function(_) => {
            return Err(MongoSqlError::new(format!(
                "{context} accepts field names only (no functions; for aggregates use \
                 db.<collection>.aggregate([...]))"
            )));
        }
        _ => {
            return Err(MongoSqlError::new(format!(
                "{context} accepts field names only (no expressions, functions or literals)"
            )));
        }
    };
    check_field(&name)?;
    Ok(name)
}

/// `USER` / `CURRENT_USER` written without parentheses.
fn is_user_keyword(function: &sqlparser::ast::Function) -> bool {
    use sqlparser::ast::FunctionArguments;
    let name = function.name.to_string();
    matches!(function.args, FunctionArguments::None)
        && function.name.0.len() == 1
        && function.over.is_none()
        && function.filter.is_none()
        && (name.eq_ignore_ascii_case("user") || name.eq_ignore_ascii_case("current_user"))
}

fn check_field(name: &str) -> Result<()> {
    if name.is_empty() || name.contains('\0') || name.split('.').any(str::is_empty) {
        return Err(MongoSqlError::new(format!(
            "`{name}` is not a valid field path"
        )));
    }
    // A key that starts with `$` is a query operator in a filter (`$where`
    // runs JavaScript): a field name never gets to be one.
    if name.split('.').any(|segment| segment.starts_with('$')) {
        return Err(MongoSqlError::new(format!(
            "field `{name}` starts with `$`; operators are not field names"
        )));
    }
    Ok(())
}

fn is_field(expr: &Expr) -> bool {
    match expr {
        Expr::Identifier(_) | Expr::CompoundIdentifier(_) => true,
        Expr::Function(function) => is_user_keyword(function),
        _ => false,
    }
}

fn literal(expr: &Expr, field: &str) -> Result<Json> {
    match expr {
        Expr::Value(value) => match &value.value {
            Value::Number(text, _) => number(text, false),
            Value::SingleQuotedString(text) => Ok(string_value(field, text)),
            Value::Boolean(b) => Ok(json!(*b)),
            Value::Null => Err(MongoSqlError::new(
                "comparing with NULL never matches in SQL: use IS NULL / IS NOT NULL",
            )),
            _ => Err(MongoSqlError::new("unsupported literal")),
        },
        Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr,
        } => match expr.as_ref() {
            Expr::Value(value) => match &value.value {
                Value::Number(text, _) => number(text, true),
                _ => Err(MongoSqlError::new("unsupported literal")),
            },
            _ => Err(MongoSqlError::new("unsupported literal")),
        },
        Expr::UnaryOp {
            op: UnaryOperator::Plus,
            expr,
        } => literal(expr, field),
        Expr::Nested(inner) => literal(inner, field),
        _ if is_field(expr) => Err(MongoSqlError::new(
            "comparing two fields is not supported: one side must be a literal \
             (a \"double-quoted\" name is a field; use 'single quotes' for text)",
        )),
        _ => Err(MongoSqlError::new(
            "values must be literals (no functions or expressions)",
        )),
    }
}

fn number(text: &str, negative: bool) -> Result<Json> {
    let signed = if negative {
        format!("-{text}")
    } else {
        text.to_string()
    };
    if let Ok(n) = signed.parse::<i64>() {
        return Ok(json!(n));
    }
    // An integer literal that does not fit 64 bits would silently become an
    // inexact double: refuse it (write 1e30 or 123456789012345678901.0 for a
    // decimal).
    if text.bytes().all(|b| b.is_ascii_digit()) {
        return Err(MongoSqlError::new(format!(
            "`{text}` does not fit in a 64-bit integer (write it with a decimal point or as \
             a 'string' if a decimal or text is meant)"
        )));
    }
    match signed.parse::<f64>() {
        Ok(n)
            if n.is_finite()
                && !text.contains(|c: char| c.is_alphabetic() && c != 'e' && c != 'E') =>
        {
            Ok(json!(n))
        }
        _ => Err(MongoSqlError::new(format!(
            "`{text}` is not a usable number"
        ))),
    }
}

/// A quoted string is a string; the one conversion is the `_id` ObjectId.
fn string_value(field: &str, text: &str) -> Json {
    if field == "_id" && text.len() == 24 && text.bytes().all(|b| b.is_ascii_hexdigit()) {
        json!({ "$oid": text })
    } else {
        json!(text)
    }
}

// -- conditions -----------------------------------------------------------------

fn filter(expr: &Expr, collection: &str) -> Result<Json> {
    match expr {
        Expr::Nested(inner) => filter(inner, collection),
        Expr::BinaryOp { left, op, right } => match op {
            BinaryOperator::And => combine("$and", expr, collection),
            BinaryOperator::Or => combine("$or", expr, collection),
            BinaryOperator::Eq
            | BinaryOperator::NotEq
            | BinaryOperator::Gt
            | BinaryOperator::GtEq
            | BinaryOperator::Lt
            | BinaryOperator::LtEq => comparison(left, op, right, collection),
            BinaryOperator::PGRegexMatch => regex(left, right, false, false, collection),
            BinaryOperator::PGRegexIMatch => regex(left, right, true, false, collection),
            BinaryOperator::PGRegexNotMatch => regex(left, right, false, true, collection),
            BinaryOperator::PGRegexNotIMatch => regex(left, right, true, true, collection),
            other => Err(MongoSqlError::new(format!(
                "operator `{other}` is not supported in WHERE"
            ))),
        },
        Expr::UnaryOp {
            op: UnaryOperator::Not,
            expr,
        } => Ok(json!({ "$nor": [filter(expr, collection)?] })),
        Expr::InList {
            expr,
            list,
            negated,
        } => {
            let name = field(expr, "IN", collection)?;
            if list.is_empty() {
                return Err(MongoSqlError::new("IN needs at least one value"));
            }
            let values = list
                .iter()
                .map(|item| literal(item, &name))
                .collect::<Result<Vec<_>>>()?;
            let operator = if *negated { "$nin" } else { "$in" };
            Ok(json!({ name: { operator: values } }))
        }
        Expr::Between {
            expr,
            negated,
            low,
            high,
        } => {
            let name = field(expr, "BETWEEN", collection)?;
            let range = json!({ name.clone(): {
                "$gte": literal(low, &name)?,
                "$lte": literal(high, &name)?,
            } });
            Ok(if *negated {
                json!({ "$nor": [range] })
            } else {
                range
            })
        }
        Expr::IsNull(expr) => {
            let name = field(expr, "IS NULL", collection)?;
            Ok(json!({ "$or": [{ name.clone(): null }, { name: { "$exists": false } }] }))
        }
        Expr::IsNotNull(expr) => {
            let name = field(expr, "IS NOT NULL", collection)?;
            Ok(json!({ name: { "$exists": true, "$ne": null } }))
        }
        Expr::Like {
            negated,
            any,
            expr,
            pattern,
            escape_char,
        }
        | Expr::ILike {
            negated,
            any,
            expr,
            pattern,
            escape_char,
        } => {
            if *any || escape_char.is_some() {
                return Err(MongoSqlError::new("LIKE ANY / ESCAPE is not supported"));
            }
            let name = field(expr, "LIKE", collection)?;
            let Expr::Value(value) = pattern.as_ref() else {
                return Err(MongoSqlError::new("LIKE needs a 'quoted pattern'"));
            };
            let Value::SingleQuotedString(pattern) = &value.value else {
                return Err(MongoSqlError::new("LIKE needs a 'quoted pattern'"));
            };
            regex_condition(&name, like_to_regex(pattern), "is", *negated)
        }
        _ => Err(MongoSqlError::new(
            "this WHERE condition is not supported (use field <op> literal, IN, BETWEEN, \
             IS NULL, LIKE, a regex operator, and AND / OR / NOT)",
        )),
    }
}

/// `a AND b AND c` -> `{"$and": [a, b, c]}`, flattening the same operator.
fn combine(key: &str, expr: &Expr, collection: &str) -> Result<Json> {
    fn collect<'a>(expr: &'a Expr, op: &BinaryOperator, out: &mut Vec<&'a Expr>) {
        match expr {
            Expr::BinaryOp {
                left,
                op: inner,
                right,
            } if inner == op => {
                collect(left, op, out);
                collect(right, op, out);
            }
            other => out.push(other),
        }
    }
    let op = if key == "$and" {
        BinaryOperator::And
    } else {
        BinaryOperator::Or
    };
    let mut operands = Vec::new();
    collect(expr, &op, &mut operands);
    let parts = operands
        .into_iter()
        .map(|operand| filter(operand, collection))
        .collect::<Result<Vec<_>>>()?;
    Ok(json!({ key: parts }))
}

fn comparison(left: &Expr, op: &BinaryOperator, right: &Expr, collection: &str) -> Result<Json> {
    // `5 < age` reads as `age > 5`
    let (name_expr, value_expr, op) = if is_field(left) {
        (left, right, op.clone())
    } else if is_field(right) {
        let flipped = match op {
            BinaryOperator::Gt => BinaryOperator::Lt,
            BinaryOperator::GtEq => BinaryOperator::LtEq,
            BinaryOperator::Lt => BinaryOperator::Gt,
            BinaryOperator::LtEq => BinaryOperator::GtEq,
            other => other.clone(),
        };
        (right, left, flipped)
    } else {
        let hyphenated = |expr: &Expr| {
            matches!(expr, Expr::BinaryOp { left, op: BinaryOperator::Minus, right }
                if is_field(left) && is_field(right))
        };
        return Err(MongoSqlError::new(
            if hyphenated(left) || hyphenated(right) {
                "a name with `-` needs double quotes (\"my-field\"), otherwise it reads as a subtraction"
            } else {
                "a comparison needs a field on one side (a literal compared with a literal is not supported)"
            },
        ));
    };
    let name = field(name_expr, "WHERE", collection)?;
    let value = literal(value_expr, &name)?;
    let operator = match op {
        BinaryOperator::Eq => return Ok(json!({ name: value })),
        BinaryOperator::NotEq => "$ne",
        BinaryOperator::Gt => "$gt",
        BinaryOperator::GtEq => "$gte",
        BinaryOperator::Lt => "$lt",
        _ => "$lte",
    };
    Ok(json!({ name: { operator: value } }))
}

fn regex(
    left: &Expr,
    right: &Expr,
    insensitive: bool,
    negated: bool,
    collection: &str,
) -> Result<Json> {
    let name = field(left, "a regex match", collection)?;
    let Expr::Value(value) = right else {
        return Err(MongoSqlError::new("a regex match needs a 'quoted pattern'"));
    };
    let Value::SingleQuotedString(pattern) = &value.value else {
        return Err(MongoSqlError::new("a regex match needs a 'quoted pattern'"));
    };
    regex_condition(
        &name,
        pattern.clone(),
        if insensitive { "i" } else { "" },
        negated,
    )
}

fn regex_condition(name: &str, pattern: String, options: &str, negated: bool) -> Result<Json> {
    if negated {
        return Ok(json!({ name: { "$not": { "$regularExpression": {
            "pattern": pattern,
            "options": options,
        } } } }));
    }
    let mut condition = Map::new();
    condition.insert("$regex".to_string(), json!(pattern));
    if !options.is_empty() {
        condition.insert("$options".to_string(), json!(options));
    }
    Ok(json!({ name: Json::Object(condition) }))
}

/// A SQL `LIKE` pattern as an anchored regex: `%` is any run, `_` any one
/// character, everything else literal.
fn like_to_regex(pattern: &str) -> String {
    let mut regex = String::from("^");
    for c in pattern.chars() {
        match c {
            '%' => regex.push_str(".*"),
            '_' => regex.push('.'),
            '.' | '^' | '$' | '*' | '+' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '|' | '\\' => {
                regex.push('\\');
                regex.push(c);
            }
            _ => regex.push(c),
        }
    }
    regex.push('$');
    regex
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    fn select(sql: &str) -> MongoSelect {
        translate(sql).unwrap_or_else(|e| panic!("{sql}: {e}"))
    }

    fn filter_of(sql: &str) -> Json {
        serde_json::from_str(&select(sql).filter.expect("a filter")).unwrap()
    }

    #[rstest]
    #[case("SELECT * FROM users WHERE age = 25", json!({"age": 25}))]
    #[case("SELECT * FROM users WHERE price > 100", json!({"price": {"$gt": 100}}))]
    #[case("SELECT * FROM users WHERE 100 < price", json!({"price": {"$gt": 100}}))]
    #[case("SELECT * FROM users WHERE price <= 9.5", json!({"price": {"$lte": 9.5}}))]
    #[case("SELECT * FROM users WHERE n >= -3", json!({"n": {"$gte": -3}}))]
    #[case("SELECT * FROM users WHERE a != 'x'", json!({"a": {"$ne": "x"}}))]
    #[case("SELECT * FROM users WHERE a <> 'x'", json!({"a": {"$ne": "x"}}))]
    #[case("SELECT * FROM users WHERE ok = true", json!({"ok": true}))]
    // a quoted number stays text; only `_id` hex becomes an ObjectId
    #[case("SELECT * FROM users WHERE zip = '02134'", json!({"zip": "02134"}))]
    #[case(
        "SELECT * FROM users WHERE _id = '507f1f77bcf86cd799439011'",
        json!({"_id": {"$oid": "507f1f77bcf86cd799439011"}})
    )]
    #[case("SELECT * FROM users WHERE _id = 'not-an-oid'", json!({"_id": "not-an-oid"}))]
    #[case("SELECT * FROM logs WHERE msg = 'it''s'", json!({"msg": "it's"}))]
    #[case(
        "SELECT * FROM users WHERE profile.city = 'Lyon'",
        json!({"profile.city": "Lyon"})
    )]
    #[case(
        "SELECT * FROM users WHERE \"user-agent\" = 'bot'",
        json!({"user-agent": "bot"})
    )]
    #[case(
        "SELECT * FROM users WHERE status IN ('a', 'b')",
        json!({"status": {"$in": ["a", "b"]}})
    )]
    #[case(
        "SELECT * FROM users WHERE age NOT IN (1, 2)",
        json!({"age": {"$nin": [1, 2]}})
    )]
    #[case(
        "SELECT * FROM products WHERE price BETWEEN 100 AND 500",
        json!({"price": {"$gte": 100, "$lte": 500}})
    )]
    #[case(
        "SELECT * FROM products WHERE price NOT BETWEEN 1 AND 2",
        json!({"$nor": [{"price": {"$gte": 1, "$lte": 2}}]})
    )]
    #[case(
        "SELECT * FROM u WHERE email IS NULL",
        json!({"$or": [{"email": null}, {"email": {"$exists": false}}]})
    )]
    #[case(
        "SELECT * FROM u WHERE bio IS NOT NULL",
        json!({"bio": {"$exists": true, "$ne": null}})
    )]
    fn where_conditions_become_the_documented_filter(#[case] sql: &str, #[case] expected: Json) {
        assert_eq!(filter_of(sql), expected);
    }

    #[rstest]
    #[case(
        "SELECT * FROM u WHERE a = 1 AND b = 2 AND c = 3",
        json!({"$and": [{"a": 1}, {"b": 2}, {"c": 3}]})
    )]
    #[case(
        "SELECT * FROM u WHERE age > 65 OR status = 'premium'",
        json!({"$or": [{"age": {"$gt": 65}}, {"status": "premium"}]})
    )]
    // precedence: AND binds tighter than OR
    #[case(
        "SELECT * FROM u WHERE a = 1 OR b = 2 AND c = 3",
        json!({"$or": [{"a": 1}, {"$and": [{"b": 2}, {"c": 3}]}]})
    )]
    // parentheses win, nested boolean expressions
    #[case(
        "SELECT * FROM u WHERE (age > 18 OR verified = true) AND role IN ('admin', 'mod')",
        json!({"$and": [
            {"$or": [{"age": {"$gt": 18}}, {"verified": true}]},
            {"role": {"$in": ["admin", "mod"]}}
        ]})
    )]
    #[case(
        "SELECT * FROM u WHERE NOT (a = 1 OR b = 2)",
        json!({"$nor": [{"$or": [{"a": 1}, {"b": 2}]}]})
    )]
    // the same field twice does not collide, unlike a merged document
    #[case(
        "SELECT * FROM u WHERE a > 1 AND a < 5",
        json!({"$and": [{"a": {"$gt": 1}}, {"a": {"$lt": 5}}]})
    )]
    // quoted strings may contain keywords and operators
    #[case(
        "SELECT * FROM logs WHERE msg = 'rate limit exceeded' AND note = 'a OR b'",
        json!({"$and": [{"msg": "rate limit exceeded"}, {"note": "a OR b"}]})
    )]
    fn boolean_structure_is_kept(#[case] sql: &str, #[case] expected: Json) {
        assert_eq!(filter_of(sql), expected);
    }

    #[rstest]
    #[case("SELECT * FROM u WHERE name LIKE 'John%'", "^John.*$")]
    #[case("SELECT * FROM u WHERE d LIKE '%wireless%'", "^.*wireless.*$")]
    #[case("SELECT * FROM u WHERE code LIKE 'A_B%'", "^A.B.*$")]
    #[case("SELECT * FROM u WHERE v LIKE 'a.b'", "^a\\.b$")]
    #[case("SELECT * FROM u WHERE v ILIKE '100%'", "^100.*$")]
    fn like_is_anchored_case_insensitive_and_escaped(#[case] sql: &str, #[case] regex: &str) {
        assert_eq!(
            filter_of(sql).as_object().unwrap().values().next().unwrap(),
            &json!({"$regex": regex, "$options": "is"})
        );
    }

    #[test]
    fn not_like_negates_the_anchored_pattern() {
        assert_eq!(
            filter_of("SELECT * FROM u WHERE name NOT LIKE 'J%'"),
            json!({"name": {"$not": {"$regularExpression": {"pattern": "^J.*$", "options": "is"}}}})
        );
    }

    #[rstest]
    #[case("line ~ 'AKIA[0-9A-Z]{16}'", json!({"line": {"$regex": "AKIA[0-9A-Z]{16}"}}))]
    #[case("name ~* '^john'", json!({"name": {"$regex": "^john", "$options": "i"}}))]
    #[case("\"user-agent\" ~ 'bot'", json!({"user-agent": {"$regex": "bot"}}))]
    #[case("\"user agent\" ~ 'bot'", json!({"user agent": {"$regex": "bot"}}))]
    #[case("address.city ~ '^Par'", json!({"address.city": {"$regex": "^Par"}}))]
    // the pattern may contain comparison characters
    #[case("line ~ 'a=b<c>'", json!({"line": {"$regex": "a=b<c>"}}))]
    #[case(
        "line !~ '^DEBUG'",
        json!({"line": {"$not": {"$regularExpression": {"pattern": "^DEBUG", "options": ""}}}})
    )]
    #[case(
        "line !~* 'x'",
        json!({"line": {"$not": {"$regularExpression": {"pattern": "x", "options": "i"}}}})
    )]
    // a tilde inside a literal is not an operator
    #[case("name = 'a ~ b'", json!({"name": "a ~ b"}))]
    fn regex_operators_translate(#[case] condition: &str, #[case] expected: Json) {
        assert_eq!(
            filter_of(&format!("SELECT * FROM logs WHERE {condition}")),
            expected
        );
    }

    #[rstest]
    #[case("SELECT * FROM users", "users")]
    #[case("SELECT * FROM \"audit events.2026\" LIMIT 10", "audit events.2026")]
    #[case("SELECT * FROM events.archive", "events.archive")]
    #[case("SELECT from_date FROM events", "events")]
    #[case("SELECT * FROM \"limit\" LIMIT 5", "limit")]
    #[case("SELECT \"from\" FROM events", "events")]
    #[case("SELECT * FROM `back tick`;", "back tick")]
    fn the_collection_comes_from_the_parser(#[case] sql: &str, #[case] collection: &str) {
        assert_eq!(select(sql).collection, collection);
    }

    #[test]
    fn projection_lists_fields_in_order_and_hides_id_unless_selected() {
        let s = select("SELECT name, \"profile.city\", age FROM users");
        assert_eq!(
            s.projection.unwrap(),
            r#"{"name":1,"profile.city":1,"age":1,"_id":0}"#
        );
        let s = select("SELECT _id, name FROM users");
        assert_eq!(s.projection.unwrap(), r#"{"_id":1,"name":1}"#);
        assert_eq!(select("SELECT * FROM users").projection, None);
    }

    #[test]
    fn order_by_keeps_its_order_and_directions() {
        let s = select("SELECT * FROM t ORDER BY z DESC, a, profile.m ASC");
        assert_eq!(s.sort.unwrap(), r#"{"z":-1,"a":1,"profile.m":1}"#);
        assert_eq!(select("SELECT * FROM t").sort, None);
    }

    #[rstest]
    #[case("SELECT * FROM t", None, None)]
    #[case("SELECT * FROM t LIMIT 5", Some(5), None)]
    #[case("SELECT * FROM t LIMIT 5 OFFSET 20", Some(5), Some(20))]
    #[case("SELECT * FROM t OFFSET 3", None, Some(3))]
    #[case("SELECT * FROM t LIMIT 0", Some(0), None)]
    #[case("SELECT * FROM t LIMIT 7;", Some(7), None)]
    fn limit_and_offset(#[case] sql: &str, #[case] limit: Option<u64>, #[case] skip: Option<u64>) {
        let s = select(sql);
        assert_eq!((s.limit, s.skip), (limit, skip));
    }

    #[test]
    fn a_malformed_limit_is_an_error_not_the_default() {
        for sql in [
            "SELECT * FROM t LIMIT abc",
            "SELECT * FROM t LIMIT -1",
            "SELECT * FROM t LIMIT 1.5",
            "SELECT * FROM t LIMIT 10 20",
            "SELECT * FROM t LIMIT ALL",
            "SELECT * FROM t LIMIT 99999999999999999999",
            "SELECT * FROM t LIMIT 5, 10",
            "SELECT * FROM t OFFSET -2",
            "SELECT * FROM t LIMIT (1 + 1)",
        ] {
            assert!(translate(sql).is_err(), "{sql} was accepted");
        }
    }

    #[rstest]
    // clauses that would be ignored
    #[case("SELECT DISTINCT a FROM t")]
    #[case("SELECT a, COUNT(*) FROM t GROUP BY a")]
    #[case("SELECT a FROM t GROUP BY a HAVING a > 1")]
    #[case("SELECT * FROM a JOIN b ON a.x = b.x")]
    #[case("SELECT * FROM a, b")]
    #[case("SELECT * FROM (SELECT * FROM a) s")]
    #[case("SELECT * FROM a UNION SELECT * FROM b")]
    #[case("WITH x AS (SELECT * FROM a) SELECT * FROM x")]
    #[case("SELECT a AS b FROM t")]
    #[case("SELECT t.* FROM t")]
    #[case("SELECT *, a FROM t")]
    #[case("SELECT a + 1 FROM t")]
    #[case("SELECT upper(a) FROM t")]
    #[case("SELECT a, a FROM t")]
    #[case("SELECT a, a.b FROM t")]
    #[case("SELECT * FROM t x")]
    #[case("SELECT * FROM t ORDER BY a NULLS FIRST")]
    #[case("SELECT * FROM t ORDER BY a, a")]
    #[case("SELECT * FROM t ORDER BY lower(a)")]
    #[case("SELECT * FROM t ORDER BY 1")]
    #[case("SELECT * FROM t FOR UPDATE")]
    #[case("SELECT TOP 5 * FROM t")]
    // conditions that would be approximated
    #[case("SELECT * FROM t WHERE a = b")]
    #[case("SELECT * FROM t WHERE a = NULL")]
    #[case("SELECT * FROM t WHERE 1 = 1")]
    #[case("SELECT * FROM t WHERE a")]
    #[case("SELECT * FROM t WHERE a + 1 = 2")]
    #[case("SELECT * FROM t WHERE lower(a) = 'x'")]
    #[case("SELECT * FROM t WHERE a IN (SELECT b FROM c)")]
    #[case("SELECT * FROM t WHERE a IN ()")]
    #[case("SELECT * FROM t WHERE a IN (1, NULL)")]
    #[case("SELECT * FROM t WHERE a LIKE b")]
    #[case("SELECT * FROM t WHERE a LIKE 'x' ESCAPE '!'")]
    #[case("SELECT * FROM t WHERE a REGEXP 'x'")]
    #[case("SELECT * FROM t WHERE a = \"b\"")]
    #[case("SELECT * FROM t WHERE a = 1 || 2")]
    #[case("SELECT * FROM t WHERE EXISTS (SELECT 1)")]
    // operators are not field names
    #[case("SELECT * FROM t WHERE \"$where\" = 'sleep(1000)'")]
    #[case("SELECT * FROM t WHERE a.\"$gt\" = 1")]
    #[case("SELECT \"$bad\" FROM t")]
    #[case("SELECT * FROM t ORDER BY \"$natural\"")]
    // not a SELECT at all
    #[case("DELETE FROM t")]
    #[case("UPDATE t SET a = 1")]
    #[case("SELECT * FROM a; SELECT * FROM b")]
    #[case("SELECT")]
    #[case("SELECT * FROM")]
    #[case("")]
    fn anything_outside_the_subset_is_an_error(#[case] sql: &str) {
        assert!(translate(sql).is_err(), "{sql} was accepted");
    }

    #[test]
    fn errors_say_what_is_unsupported() {
        let error = translate("SELECT a, COUNT(*) FROM t GROUP BY a")
            .unwrap_err()
            .to_string();
        assert!(error.contains("not supported"), "{error}");
        let error = translate("SELECT * FROM t WHERE a = NULL")
            .unwrap_err()
            .to_string();
        assert!(error.contains("IS NULL"), "{error}");
    }

    #[test]
    fn user_and_current_user_are_field_names() {
        let s = select(
            "SELECT user, current_user FROM sessions WHERE user = 'ada' ORDER BY current_user",
        );
        assert_eq!(
            serde_json::from_str::<Json>(&s.projection.unwrap()).unwrap(),
            json!({"user": 1, "current_user": 1, "_id": 0})
        );
        assert_eq!(
            serde_json::from_str::<Json>(&s.filter.unwrap()).unwrap(),
            json!({"user": "ada"})
        );
        assert_eq!(s.sort.unwrap(), r#"{"current_user":1}"#);
        // other niladic keywords stay refused: they are not field names
        assert!(translate("SELECT current_date FROM sessions").is_err());
    }

    #[rstest]
    #[case("SELECT users.name FROM users", Some(r#"{"name":1,"_id":0}"#), None)]
    #[case("SELECT * FROM users WHERE users.age > 3", None, Some(json!({"age": {"$gt": 3}})))]
    #[case("SELECT * FROM users ORDER BY users.name", None, None)]
    // a field that is called like the collection is reached through the qualifier
    #[case(
        "SELECT users.users.name FROM users",
        Some(r#"{"users.name":1,"_id":0}"#),
        None
    )]
    #[case(
        "SELECT events.archive.kind FROM events.archive",
        Some(r#"{"kind":1,"_id":0}"#),
        None
    )]
    // a qualifier that is not the collection is a nested path
    #[case(
        "SELECT profile.city FROM users",
        Some(r#"{"profile.city":1,"_id":0}"#),
        None
    )]
    // no field after it: it is a field
    #[case("SELECT users FROM users", Some(r#"{"users":1,"_id":0}"#), None)]
    fn a_column_qualified_by_the_collection_is_that_column(
        #[case] sql: &str,
        #[case] projection: Option<&str>,
        #[case] filter: Option<Json>,
    ) {
        let s = select(sql);
        assert_eq!(s.projection.as_deref(), projection);
        if let Some(filter) = filter {
            assert_eq!(
                serde_json::from_str::<Json>(&s.filter.unwrap()).unwrap(),
                filter
            );
        }
        if sql.contains("ORDER BY") {
            assert_eq!(s.sort.as_deref(), Some(r#"{"name":1}"#));
        }
    }

    #[rstest]
    #[case("SELECT * FROM c WHERE n = 9223372036854775808")]
    #[case("SELECT * FROM c WHERE n = 12345678901234567890")]
    #[case("SELECT * FROM c WHERE n > -9223372036854775809")]
    #[case("SELECT * FROM c WHERE n IN (1, 99999999999999999999)")]
    fn integers_beyond_64_bits_are_errors_not_rounded(#[case] sql: &str) {
        let error = translate(sql).expect_err("out of range").to_string();
        assert!(error.contains("64-bit"), "{error}");
    }

    #[rstest]
    #[case("SELECT * FROM c WHERE n = 9223372036854775807", json!({"n": 9223372036854775807_i64}))]
    #[case("SELECT * FROM c WHERE n = -9223372036854775808", json!({"n": -9223372036854775808_i64}))]
    #[case("SELECT * FROM c WHERE n < 1e30", json!({"n": {"$lt": 1e30}}))]
    #[case("SELECT * FROM c WHERE n < 12345678901234567890.5", json!({"n": {"$lt": 12345678901234567890.5}}))]
    fn integers_at_the_limit_and_decimals_still_work(#[case] sql: &str, #[case] expected: Json) {
        assert_eq!(filter_of(sql), expected);
    }

    #[rstest]
    #[case("SELECT * FROM my-coll")]
    #[case("SELECT * FROM 2024_logs")]
    #[case("SELECT * FROM logs-2024 WHERE a = 1")]
    #[case("SELECT my-field FROM c")]
    #[case("SELECT * FROM c WHERE my-field = 1")]
    #[case("SELECT * FROM c ORDER BY my-field")]
    fn names_that_are_not_plain_identifiers_suggest_double_quotes(#[case] sql: &str) {
        let error = translate(sql).expect_err("not an identifier").to_string();
        assert!(error.contains("double quotes"), "{sql}: {error}");
    }

    #[test]
    fn double_quoted_names_are_accepted() {
        assert_eq!(select("SELECT * FROM \"my-coll\"").collection, "my-coll");
        assert_eq!(
            select("SELECT * FROM \"2024_logs\"").collection,
            "2024_logs"
        );
        assert_eq!(
            select("SELECT \"my-field\" FROM c").projection.as_deref(),
            Some(r#"{"my-field":1,"_id":0}"#)
        );
    }

    #[test]
    fn count_star_is_one_count_of_the_filter() {
        let s = select("SELECT count(*) FROM orders WHERE status = 'open' AND total > 5");
        assert!(s.count);
        assert_eq!(s.collection, "orders");
        assert_eq!(
            serde_json::from_str::<Json>(&s.filter.unwrap()).unwrap(),
            json!({"$and": [{"status": "open"}, {"total": {"$gt": 5}}]})
        );
        assert!(select("SELECT COUNT(*) FROM orders").count);
        assert!(!select("SELECT * FROM orders").count);
    }

    #[rstest]
    #[case("SELECT count(*), status FROM orders")]
    #[case("SELECT status, count(*) FROM orders")]
    #[case("SELECT count(status) FROM orders")]
    #[case("SELECT count(DISTINCT status) FROM orders")]
    #[case("SELECT count(*) AS n FROM orders")]
    #[case("SELECT count(*) FROM orders GROUP BY status")]
    #[case("SELECT count(*) FROM orders ORDER BY status")]
    #[case("SELECT count(*) FROM orders LIMIT 1")]
    #[case("SELECT sum(total) FROM orders")]
    #[case("SELECT max(total) FROM orders")]
    fn every_other_aggregate_form_is_refused_and_points_at_aggregate(#[case] sql: &str) {
        let error = translate(sql).expect_err("not supported").to_string();
        assert!(error.contains("aggregate"), "{sql}: {error}");
    }
}
