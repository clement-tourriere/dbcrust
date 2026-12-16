//! The MongoDB shell input language DBCrust executes.
//!
//! A MongoDB "query" is a line of mongosh-style text. This module is the
//! single judge of what that text means: the MongoDB driver executes exactly
//! the [`MongoCommand`] that [`parse`] returns, the `--read-only` guard
//! accepts exactly what parses (minus aggregate write stages), and the
//! `\find` / `\aggregate` backslash commands use [`parse_find_arguments`] /
//! [`parse_aggregate_arguments`]. There is no JavaScript evaluator: anything
//! outside this grammar is an error, never a guess.
//!
//! ```text
//! db.<collection>                                   (shorthand for an unfiltered find)
//! db.<collection>.find([filter [, projection]])     .limit(n) .skip(n) .sort({field: 1|-1})  (any order, once each)
//! db.<collection>.aggregate([ {stage}, … ])         (exactly one array, no chain)
//! db.stats()   dbStats   db.runCommand({ dbStats: 1 })
//! ```
//!
//! Arguments are strict JSON (double-quoted keys and strings; the one
//! exception is the historical unquoted `dbStats` key of `runCommand`). The
//! collection is the text between `db.` and the **last** dot before the first
//! opening parenthesis, so `db.logs.2024.find()` reads collection `logs.2024`.
//! One terminal semicolon is allowed; a second statement, a trailing comma, a
//! third `find` argument or an unsupported method (`.pretty()`, `.remove()`,
//! `.toArray()`) is an error. Argument slices are returned verbatim so a
//! driver can decode them without losing key order (a sort of
//! `{"z": -1, "a": 1}` keeps `z` first).
//!
//! Every JSON argument is checked for duplicate object keys at any depth:
//! the BSON a driver builds and the guard's reading of the same text cannot
//! then disagree about which duplicate wins.

use serde::de::{self, Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use std::collections::HashSet;
use std::fmt;

/// Documents returned by `find` when no `.limit()` is given.
pub const DEFAULT_FIND_LIMIT: i64 = 100;

/// Why a piece of MongoDB shell text is not in the supported grammar. The
/// message never repeats the query (it may hold secrets or be huge).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MongoCommandError(String);

impl MongoCommandError {
    fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl fmt::Display for MongoCommandError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for MongoCommandError {}

type Result<T> = std::result::Result<T, MongoCommandError>;

/// One parsed shell command, borrowing the JSON text it was parsed from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MongoCommand<'a> {
    /// `db.<collection>`: every document, up to the default limit.
    Collection(&'a str),
    Find(Find<'a>),
    Aggregate(Aggregate<'a>),
    /// `db.stats()`, `dbStats` or `db.runCommand({ dbStats: 1 })`.
    Stats,
}

/// `db.<collection>.find(filter, projection).sort().skip().limit()`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Find<'a> {
    pub collection: &'a str,
    /// JSON object, verbatim.
    pub filter: Option<&'a str>,
    /// JSON object, verbatim.
    pub projection: Option<&'a str>,
    /// JSON object of `field: 1 | -1`, verbatim (key order is significant).
    pub sort: Option<&'a str>,
    pub skip: Option<u64>,
    /// Positive; `None` means [`DEFAULT_FIND_LIMIT`].
    pub limit: Option<i64>,
}

/// `db.<collection>.aggregate([...])`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Aggregate<'a> {
    pub collection: &'a str,
    /// JSON array of single-stage documents, verbatim.
    pub pipeline: &'a str,
    /// Some object in the pipeline has a decoded key `$out` or `$merge`: the
    /// aggregation writes to a collection.
    pub writes: bool,
}

/// Whether `input` is shell text (`db.…` or the bare `dbStats`) rather than
/// SQL or a raw collection name.
pub fn is_shell_input(input: &str) -> bool {
    let trimmed = strip_terminator(input.trim());
    trimmed.starts_with("db.") || trimmed == "dbStats"
}

/// Parse one shell command. See the module docs for the grammar.
pub fn parse(input: &str) -> Result<MongoCommand<'_>> {
    let text = strip_terminator(input.trim());
    if text == "dbStats" {
        return Ok(MongoCommand::Stats);
    }
    let Some(rest) = text.strip_prefix("db.") else {
        return Err(MongoCommandError::new(
            "MongoDB shell commands start with `db.`",
        ));
    };
    let Some(open) = rest.find('(') else {
        // `db.<collection>` with no call
        validate_collection(rest)?;
        return Ok(MongoCommand::Collection(rest));
    };

    let head = &rest[..open];
    let (collection, method) = match head.rfind('.') {
        Some(dot) => (Some(&head[..dot]), head[dot + 1..].trim()),
        None => (None, head.trim()),
    };
    let group = scan_group(rest, open)?;
    let args = split_arguments(&rest[open + 1..group.end - 1], &group, open + 1)?;
    let tail = &rest[group.end..];

    match (collection, method) {
        (None, "stats") => {
            expect_no_arguments(&args, "stats")?;
            expect_end(tail)?;
            Ok(MongoCommand::Stats)
        }
        (None, "runCommand") => {
            expect_end(tail)?;
            match args.as_slice() {
                [command] if is_stats_command(command) => Ok(MongoCommand::Stats),
                _ => Err(MongoCommandError::new(
                    "only `db.runCommand({ dbStats: 1 })` is supported",
                )),
            }
        }
        (None, method) => Err(unsupported_method(method)),
        (Some(collection), "find") => {
            validate_collection(collection)?;
            parse_find(collection, &args, tail)
        }
        (Some(collection), "aggregate") => {
            validate_collection(collection)?;
            expect_end(tail)?;
            let [pipeline] = args.as_slice() else {
                return Err(MongoCommandError::new(
                    "aggregate takes exactly one argument: the pipeline array",
                ));
            };
            let writes = parse_pipeline(pipeline)?;
            Ok(MongoCommand::Aggregate(Aggregate {
                collection,
                pipeline,
                writes,
            }))
        }
        (Some(_), method) => Err(unsupported_method(method)),
    }
}

/// Arguments of the `\find <collection> [filter] [projection] [limit]`
/// command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FindArguments<'a> {
    pub collection: &'a str,
    pub filter: Option<&'a str>,
    pub projection: Option<&'a str>,
    pub limit: Option<i64>,
}

/// Parse `\find` arguments: a collection word, up to two balanced JSON
/// objects (spaces and strings inside them preserved) and an optional final
/// positive integer.
pub fn parse_find_arguments(args: &str) -> Result<FindArguments<'_>> {
    let args = args.trim();
    let split = args.find(char::is_whitespace).unwrap_or(args.len());
    let collection = &args[..split];
    validate_collection(collection)?;

    let mut rest = args[split..].trim_start();
    let mut objects: Vec<&str> = Vec::new();
    let mut limit = None;
    while !rest.is_empty() {
        if rest.starts_with('{') {
            if objects.len() == 2 {
                return Err(MongoCommandError::new(
                    "\\find takes at most a filter and a projection",
                ));
            }
            let group = scan_group(rest, 0)?;
            let object = &rest[..group.end];
            parse_object(object, "argument")?;
            objects.push(object);
            rest = rest[group.end..].trim_start();
        } else if rest.bytes().all(|b| b.is_ascii_digit()) {
            limit = Some(parse_limit(rest)?);
            rest = "";
        } else {
            return Err(MongoCommandError::new(
                "\\find expects JSON objects for the filter and projection, then an optional limit",
            ));
        }
    }
    Ok(FindArguments {
        collection,
        filter: objects.first().copied(),
        projection: objects.get(1).copied(),
        limit,
    })
}

/// Parse `\aggregate <collection> <pipeline>`: the collection word, then the
/// whole remainder as one pipeline array. Returns the collection, the
/// pipeline text and whether the pipeline writes (`$out` / `$merge`).
pub fn parse_aggregate_arguments(args: &str) -> Result<(&str, &str, bool)> {
    let args = args.trim();
    let split = args.find(char::is_whitespace).unwrap_or(args.len());
    let collection = &args[..split];
    validate_collection(collection)?;
    let pipeline = args[split..].trim();
    let writes = parse_pipeline(pipeline)?;
    Ok((collection, pipeline, writes))
}

// -- find ---------------------------------------------------------------------

fn parse_find<'a>(
    collection: &'a str,
    args: &[&'a str],
    tail: &'a str,
) -> Result<MongoCommand<'a>> {
    if args.len() > 2 {
        return Err(MongoCommandError::new(
            "find takes at most two arguments: filter and projection",
        ));
    }
    for argument in args {
        parse_object(argument, "find argument")?;
    }
    let mut find = Find {
        collection,
        filter: args.first().copied(),
        projection: args.get(1).copied(),
        sort: None,
        skip: None,
        limit: None,
    };

    let mut rest = tail.trim_start();
    while !rest.is_empty() {
        let Some(after_dot) = rest.strip_prefix('.') else {
            return Err(MongoCommandError::new(
                "unexpected text after the call (a second statement is not supported)",
            ));
        };
        let name_end = after_dot
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(after_dot.len());
        let name = &after_dot[..name_end];
        let after_name = after_dot[name_end..].trim_start();
        if !after_name.starts_with('(') {
            return Err(MongoCommandError::new(
                "expected `(` after the modifier name",
            ));
        }
        let open = after_dot.len() - after_name.len();
        let group = scan_group(after_dot, open)?;
        let modifier_args = split_arguments(&after_dot[open + 1..group.end - 1], &group, open + 1)?;
        rest = after_dot[group.end..].trim_start();

        let [argument] = modifier_args.as_slice() else {
            return Err(MongoCommandError::new(format!(
                "{name}() takes exactly one argument"
            )));
        };
        match name {
            "limit" if find.limit.is_none() => find.limit = Some(parse_limit(argument)?),
            "skip" if find.skip.is_none() => find.skip = Some(parse_skip(argument)?),
            "sort" if find.sort.is_none() => {
                validate_sort(argument)?;
                find.sort = Some(argument);
            }
            "limit" | "skip" | "sort" => {
                return Err(MongoCommandError::new(format!(
                    "{name}() was given more than once"
                )));
            }
            other => return Err(unsupported_method(other)),
        }
    }
    Ok(MongoCommand::Find(find))
}

fn parse_limit(text: &str) -> Result<i64> {
    let value = parse_decimal(text, "limit")?;
    if value == 0 {
        return Err(MongoCommandError::new(
            "limit must be positive (limit(0) means unbounded in MongoDB; omit it for the default of 100)",
        ));
    }
    Ok(value)
}

fn parse_skip(text: &str) -> Result<u64> {
    parse_decimal(text, "skip").map(|value| value as u64)
}

/// A non-negative decimal integer that fits an `i64`: digits only, no sign,
/// fraction or exponent.
fn parse_decimal(text: &str, what: &str) -> Result<i64> {
    let text = text.trim();
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return Err(MongoCommandError::new(format!(
            "{what} must be a whole decimal number such as 10"
        )));
    }
    text.parse::<i64>()
        .map_err(|_| MongoCommandError::new(format!("{what} is too large")))
}

fn validate_sort(text: &str) -> Result<()> {
    let Node::Object(entries) = parse_node(text, "sort")? else {
        return Err(MongoCommandError::new("sort takes a JSON object"));
    };
    if entries.is_empty() {
        return Err(MongoCommandError::new("sort needs at least one field"));
    }
    for (field, direction) in &entries {
        if field.is_empty() {
            return Err(MongoCommandError::new("sort field names cannot be empty"));
        }
        if !matches!(direction, Node::Int(1) | Node::Int(-1)) {
            return Err(MongoCommandError::new(
                "sort directions must be the integers 1 or -1",
            ));
        }
    }
    Ok(())
}

// -- aggregate ----------------------------------------------------------------

/// Validate a pipeline array of single-stage documents; whether it writes.
fn parse_pipeline(text: &str) -> Result<bool> {
    let node = parse_node(text, "pipeline")?;
    let Node::Array(stages) = &node else {
        return Err(MongoCommandError::new("the pipeline must be a JSON array"));
    };
    for stage in stages {
        match stage {
            Node::Object(entries) if entries.len() == 1 => {}
            _ => {
                return Err(MongoCommandError::new(
                    "every pipeline stage must be a document with exactly one stage key",
                ));
            }
        }
    }
    Ok(node.has_key_anywhere(&["$out", "$merge"]))
}

/// `{ dbStats: 1 }` (historical spelling) or `{"dbStats": 1}`, with any
/// whitespace between the tokens.
fn is_stats_command(argument: &str) -> bool {
    let inner = match argument
        .trim()
        .strip_prefix('{')
        .and_then(|s| s.strip_suffix('}'))
    {
        Some(inner) => inner.trim(),
        None => return false,
    };
    let after_key = inner
        .strip_prefix("\"dbStats\"")
        .or_else(|| inner.strip_prefix("dbStats"));
    after_key
        .and_then(|rest| rest.trim_start().strip_prefix(':'))
        .is_some_and(|value| value.trim() == "1")
}

// -- shared pieces ------------------------------------------------------------

fn strip_terminator(text: &str) -> &str {
    text.strip_suffix(';').map_or(text, str::trim_end)
}

fn unsupported_method(method: &str) -> MongoCommandError {
    let readable = !method.is_empty()
        && method.len() <= 40
        && method
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$');
    if readable {
        MongoCommandError::new(format!(
            "unsupported MongoDB method `{method}`; supported: find (with .limit/.skip/.sort), \
             aggregate, stats"
        ))
    } else {
        MongoCommandError::new("unsupported MongoDB command")
    }
}

fn expect_end(tail: &str) -> Result<()> {
    if tail.trim().is_empty() {
        Ok(())
    } else {
        Err(MongoCommandError::new(
            "unexpected text after the call (chains and second statements are not supported)",
        ))
    }
}

fn expect_no_arguments(args: &[&str], method: &str) -> Result<()> {
    if args.is_empty() {
        Ok(())
    } else {
        Err(MongoCommandError::new(format!(
            "{method}() takes no arguments"
        )))
    }
}

/// A collection name: non-empty dotted segments, no control characters, no
/// delimiters, no surrounding whitespace (embedded spaces are fine).
fn validate_collection(name: &str) -> Result<()> {
    if name.is_empty() {
        return Err(MongoCommandError::new("the collection name is empty"));
    }
    if name.trim() != name {
        return Err(MongoCommandError::new(
            "the collection name has leading or trailing whitespace",
        ));
    }
    if name.chars().any(char::is_control) {
        return Err(MongoCommandError::new(
            "the collection name has a control character",
        ));
    }
    if name.split('.').any(str::is_empty) {
        return Err(MongoCommandError::new(
            "the collection name has an empty segment",
        ));
    }
    if name.contains(['(', ')', '[', ']', '{', '}', '"', '\'', ',', ';']) {
        return Err(MongoCommandError::new(
            "the collection name has a stray delimiter",
        ));
    }
    Ok(())
}

/// Where a bracketed group closes, and the commas directly inside it.
#[derive(Debug)]
struct Group {
    /// Offset just past the closing delimiter.
    end: usize,
    /// Offsets of the commas at the group's own nesting depth.
    commas: Vec<usize>,
}

/// Scan the group opened by the delimiter at `open` in `text`: nested
/// `()[]{}` must match, and double-quoted strings (with backslash escapes)
/// are opaque. Works on bytes: every delimiter is ASCII, so slices at these
/// offsets are always on character boundaries.
fn scan_group(text: &str, open: usize) -> Result<Group> {
    let bytes = text.as_bytes();
    let closer = |opener: u8| match opener {
        b'(' => Some(b')'),
        b'[' => Some(b']'),
        b'{' => Some(b'}'),
        _ => None,
    };
    let Some(first) = bytes.get(open).copied().and_then(closer) else {
        return Err(MongoCommandError::new("expected an opening delimiter"));
    };
    let mut expected = vec![first];
    let mut commas = Vec::new();
    let mut in_string = false;
    let mut escaped = false;

    for (index, &byte) in bytes.iter().enumerate().skip(open + 1) {
        if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
            continue;
        }
        match byte {
            b'"' => in_string = true,
            b'(' | b'[' | b'{' => expected.push(closer(byte).unwrap_or(byte)),
            b')' | b']' | b'}' => {
                if expected.pop() != Some(byte) {
                    return Err(MongoCommandError::new("mismatched brackets"));
                }
                if expected.is_empty() {
                    return Ok(Group {
                        end: index + 1,
                        commas,
                    });
                }
            }
            b',' if expected.len() == 1 => commas.push(index),
            _ => {}
        }
    }
    Err(MongoCommandError::new(if in_string {
        "unterminated string"
    } else {
        "missing closing bracket"
    }))
}

/// Split the text inside a call's parentheses at the commas `scan_group`
/// found. `base` is the offset of `inner` within the scanned text. No
/// argument at all is an empty list; an empty slot is an error.
fn split_arguments<'a>(inner: &'a str, group: &Group, base: usize) -> Result<Vec<&'a str>> {
    if inner.trim().is_empty() && group.commas.is_empty() {
        return Ok(Vec::new());
    }
    let mut slices = Vec::with_capacity(group.commas.len() + 1);
    let mut start = 0;
    for &comma in &group.commas {
        slices.push(&inner[start..comma - base]);
        start = comma - base + 1;
    }
    slices.push(&inner[start..]);

    slices
        .into_iter()
        .map(|slice| {
            let trimmed = slice.trim();
            if trimmed.is_empty() {
                Err(MongoCommandError::new("an argument is empty (stray comma)"))
            } else {
                Ok(trimmed)
            }
        })
        .collect()
}

// -- strict JSON --------------------------------------------------------------

/// A JSON value with its object entries in text order. Deserializing it fails
/// on a duplicate object key at any depth.
#[derive(Debug)]
enum Node {
    Scalar,
    /// A whole-number JSON value that fits an `i64`.
    Int(i64),
    Array(Vec<Node>),
    Object(Vec<(String, Node)>),
}

impl Node {
    /// Whether any object, at any depth, has one of `keys` as a decoded key
    /// (so `"\u0024out"` counts, and a string value `"$out"` does not).
    fn has_key_anywhere(&self, keys: &[&str]) -> bool {
        match self {
            Node::Scalar | Node::Int(_) => false,
            Node::Array(items) => items.iter().any(|item| item.has_key_anywhere(keys)),
            Node::Object(entries) => entries
                .iter()
                .any(|(key, value)| keys.contains(&key.as_str()) || value.has_key_anywhere(keys)),
        }
    }
}

impl<'de> Deserialize<'de> for Node {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct NodeVisitor;

        impl<'de> Visitor<'de> for NodeVisitor {
            type Value = Node;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON value")
            }

            fn visit_bool<E>(self, _: bool) -> std::result::Result<Node, E> {
                Ok(Node::Scalar)
            }
            fn visit_i64<E>(self, value: i64) -> std::result::Result<Node, E> {
                Ok(Node::Int(value))
            }
            fn visit_u64<E>(self, value: u64) -> std::result::Result<Node, E> {
                Ok(i64::try_from(value).map_or(Node::Scalar, Node::Int))
            }
            fn visit_f64<E>(self, _: f64) -> std::result::Result<Node, E> {
                Ok(Node::Scalar)
            }
            fn visit_str<E>(self, _: &str) -> std::result::Result<Node, E> {
                Ok(Node::Scalar)
            }
            fn visit_unit<E>(self) -> std::result::Result<Node, E> {
                Ok(Node::Scalar)
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Node, A::Error> {
                let mut items = Vec::new();
                while let Some(item) = seq.next_element::<Node>()? {
                    items.push(item);
                }
                Ok(Node::Array(items))
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Node, A::Error> {
                let mut seen = HashSet::new();
                let mut entries = Vec::new();
                while let Some(key) = map.next_key::<String>()? {
                    if !seen.insert(key.clone()) {
                        return Err(de::Error::custom("duplicate key in an object"));
                    }
                    entries.push((key, map.next_value::<Node>()?));
                }
                Ok(Node::Object(entries))
            }
        }

        deserializer.deserialize_any(NodeVisitor)
    }
}

fn parse_node(text: &str, what: &str) -> Result<Node> {
    serde_json::from_str::<Node>(text)
        .map_err(|e| MongoCommandError::new(format!("invalid JSON in {what}: {e}")))
}

/// `text` must be a JSON object.
fn parse_object(text: &str, what: &str) -> Result<()> {
    match parse_node(text, what)? {
        Node::Object(_) => Ok(()),
        _ => Err(MongoCommandError::new(format!(
            "the {what} must be a JSON object"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    fn find(input: &str) -> Find<'_> {
        match parse(input) {
            Ok(MongoCommand::Find(find)) => find,
            other => panic!("expected find for {input}: {other:?}"),
        }
    }

    #[test]
    fn the_full_example_parses_with_every_part() {
        let input = r#"db.a.b.find({"x":[1,2],"s":"a, ) .find( dbStats \" …"},{"name":1,"_id":0}).skip(2).sort({"z":-1,"a":1}).limit(3);"#;
        let parsed = find(input);
        assert_eq!(parsed.collection, "a.b");
        assert_eq!(
            parsed.filter,
            Some(r#"{"x":[1,2],"s":"a, ) .find( dbStats \" …"}"#)
        );
        assert_eq!(parsed.projection, Some(r#"{"name":1,"_id":0}"#));
        assert_eq!(parsed.sort, Some(r#"{"z":-1,"a":1}"#));
        assert_eq!(parsed.skip, Some(2));
        assert_eq!(parsed.limit, Some(3));
    }

    #[test]
    fn modifier_order_does_not_matter() {
        let a = find(r#"db.c.find({}).limit(3).skip(2).sort({"z":-1,"a":1})"#);
        let b = find(r#"db.c.find({}).sort({"z":-1,"a":1}).limit(3).skip(2)"#);
        assert_eq!((a.sort, a.skip, a.limit), (b.sort, b.skip, b.limit));
        // Sort key order is the text order, not alphabetical
        assert_eq!(a.sort, Some(r#"{"z":-1,"a":1}"#));
    }

    #[rstest]
    #[case::bare("db.users.find()", None, None)]
    #[case::empty_doc("db.users.find({})", Some("{}"), None)]
    fn find_without_arguments(
        #[case] input: &str,
        #[case] filter: Option<&str>,
        #[case] projection: Option<&str>,
    ) {
        let parsed = find(input);
        assert_eq!(parsed.filter, filter);
        assert_eq!(parsed.projection, projection);
        assert_eq!((parsed.sort, parsed.skip, parsed.limit), (None, None, None));
    }

    #[rstest]
    #[case("db.users.find()", "users")]
    #[case("db.users.find();", "users")]
    #[case("  db.users.find ( ) ;  ", "users")]
    #[case("db.my collection.find()", "my collection")]
    #[case("db.logs.2024.find()", "logs.2024")]
    #[case("db.a.b.c.find({})", "a.b.c")]
    fn collection_is_before_the_last_dot_before_the_first_paren(
        #[case] input: &str,
        #[case] collection: &str,
    ) {
        assert_eq!(find(input).collection, collection);
    }

    #[rstest]
    #[case("db.users")]
    #[case("db.users;")]
    #[case("db.my coll")]
    #[case("db.a.b")]
    fn bare_collection_shorthand(#[case] input: &str) {
        assert!(
            matches!(parse(input), Ok(MongoCommand::Collection(_))),
            "{input}"
        );
    }

    #[test]
    fn limit_defaults_and_skip_zero_is_accepted() {
        assert_eq!(find("db.c.find()").limit, None);
        assert_eq!(DEFAULT_FIND_LIMIT, 100);
        assert_eq!(find("db.c.find().skip(0)").skip, Some(0));
        assert_eq!(
            find("db.c.find().limit(9223372036854775807)").limit,
            Some(i64::MAX)
        );
    }

    #[rstest]
    #[case::zero("db.c.find().limit(0)")]
    #[case::negative("db.c.find().limit(-1)")]
    #[case::overflow("db.c.find().limit(9223372036854775808)")]
    #[case::float("db.c.find().limit(1.5)")]
    #[case::exponent("db.c.find().limit(1e2)")]
    #[case::plus("db.c.find().limit(+1)")]
    #[case::string("db.c.find().limit(\"3\")")]
    #[case::empty("db.c.find().limit()")]
    #[case::skip_negative("db.c.find().skip(-1)")]
    #[case::skip_overflow("db.c.find().skip(9223372036854775808)")]
    #[case::skip_float("db.c.find().skip(2.0)")]
    #[case::repeated_limit("db.c.find().limit(1).limit(2)")]
    #[case::repeated_skip("db.c.find().skip(1).skip(2)")]
    #[case::repeated_sort("db.c.find().sort({\"a\":1}).sort({\"b\":1})")]
    #[case::empty_sort("db.c.find().sort({})")]
    #[case::sort_zero("db.c.find().sort({\"a\":0})")]
    #[case::sort_float("db.c.find().sort({\"a\":1.0})")]
    #[case::sort_string("db.c.find().sort({\"a\":\"asc\"})")]
    #[case::sort_empty_name("db.c.find().sort({\"\":1})")]
    #[case::sort_array("db.c.find().sort([1])")]
    #[case::sort_duplicate_key("db.c.find().sort({\"a\":1,\"a\":-1})")]
    #[case::two_args_to_limit("db.c.find().limit(1,2)")]
    fn invalid_modifiers_are_rejected(#[case] input: &str) {
        assert!(parse(input).is_err(), "{input}");
    }

    #[rstest]
    #[case::missing_closer("db.c.find({\"a\":1}")]
    #[case::extra_closer("db.c.find({})}")]
    #[case::mismatch("db.c.find({\"a\":[1})")]
    #[case::third_argument("db.c.find({},{},{})")]
    #[case::trailing_comma("db.c.find({},)")]
    #[case::leading_comma("db.c.find(,{})")]
    #[case::only_comma("db.c.find(,)")]
    #[case::second_statement("db.a.find(); db.b.find()")]
    #[case::double_semicolon("db.a.find();;")]
    #[case::pretty("db.c.find().pretty()")]
    #[case::remove("db.c.remove({})")]
    #[case::insert("db.c.insertOne({\"a\":1})")]
    #[case::count("db.c.countDocuments({})")]
    #[case::find_one("db.c.findOne({})")]
    #[case::chain_after_unsupported("db.c.find({}).toArray()")]
    #[case::unquoted_key("db.c.find({a:1})")]
    #[case::single_quotes("db.c.find({'a':1})")]
    #[case::array_filter("db.c.find([1])")]
    #[case::scalar_filter("db.c.find(1)")]
    #[case::bad_json("db.c.find({\"a\":})")]
    #[case::duplicate_key("db.c.find({\"a\":1,\"a\":2})")]
    #[case::nested_duplicate("db.c.find({\"a\":{\"b\":1,\"b\":2}})")]
    #[case::unterminated_string("db.c.find({\"a\":\"x})")]
    #[case::js_constructor("db.c.find({\"a\":new Date()})")]
    #[case::empty_collection("db..find()")]
    #[case::empty_segment("db.a..b.find()")]
    #[case::trailing_dot("db.a..find()")]
    #[case::control_char("db.a\u{1}b.find()")]
    #[case::stray_delimiter("db.a}b.find()")]
    #[case::leading_space_collection("db. a.find()")]
    #[case::no_collection("db.find()")]
    #[case::not_db("users.find()")]
    #[case::dbstats_with_junk("dbStats extra")]
    #[case::empty("")]
    fn malformed_input_is_rejected(#[case] input: &str) {
        assert!(parse(input).is_err(), "{input}");
    }

    #[test]
    fn strings_may_hold_any_delimiter_or_escape() {
        let input = r#"db.c.find({"s":"\\\\ ) } ] \" , db.x.find( $out"},{})"#;
        let parsed = find(input);
        assert_eq!(parsed.collection, "c");
        assert_eq!(parsed.projection, Some("{}"));
        // Escaped backslash right before a closing quote
        let parsed = find(r#"db.c.find({"p":"C:\\"}).limit(2)"#);
        assert_eq!(parsed.limit, Some(2));
        assert_eq!(parsed.filter, Some(r#"{"p":"C:\\"}"#));
    }

    #[test]
    fn unicode_is_preserved() {
        let parsed = find("db.café.find({\"nom\":\"Zoë ✓\"}).limit(1)");
        assert_eq!(parsed.collection, "café");
        assert_eq!(parsed.filter, Some("{\"nom\":\"Zoë ✓\"}"));
    }

    #[test]
    fn aggregate_takes_one_array() {
        let MongoCommand::Aggregate(aggregate) =
            parse(r#"db.orders.aggregate([{"$match":{"a":1}},{"$group":{"_id":"$s"}}]);"#).unwrap()
        else {
            panic!("expected aggregate");
        };
        assert_eq!(aggregate.collection, "orders");
        assert_eq!(
            aggregate.pipeline,
            r#"[{"$match":{"a":1}},{"$group":{"_id":"$s"}}]"#
        );
        assert!(!aggregate.writes);
        let MongoCommand::Aggregate(empty) = parse("db.o.aggregate([])").unwrap() else {
            panic!();
        };
        assert_eq!(empty.pipeline, "[]");
    }

    #[rstest]
    #[case::chain("db.o.aggregate([]).toArray()")]
    #[case::options("db.o.aggregate([], {\"allowDiskUse\": true})")]
    #[case::no_args("db.o.aggregate()")]
    #[case::object("db.o.aggregate({\"$match\":{}})")]
    #[case::bare_stage("db.o.aggregate([1])")]
    #[case::two_keys_in_stage("db.o.aggregate([{\"$match\":{},\"$limit\":1}])")]
    #[case::empty_stage("db.o.aggregate([{}])")]
    #[case::duplicate_stage_key("db.o.aggregate([{\"$out\":\"a\",\"$out\":\"b\"}])")]
    #[case::trailing_comma("db.o.aggregate([{\"$match\":{}},])")]
    fn aggregate_rejects(#[case] input: &str) {
        assert!(parse(input).is_err(), "{input}");
    }

    #[rstest]
    #[case::out(r#"db.o.aggregate([{"$out":"dest"}])"#, true)]
    #[case::merge(r#"db.o.aggregate([{"$merge":{"into":"x"}}])"#, true)]
    #[case::unicode_escape(r#"db.o.aggregate([{"\u0024out":"dest"}])"#, true)]
    #[case::unicode_escape_merge(r#"db.o.aggregate([{"\u0024merge":{"into":"x"}}])"#, true)]
    #[case::nested(r#"db.o.aggregate([{"$facet":{"a":[{"$out":"x"}]}}])"#, true)]
    #[case::string_value(r#"db.o.aggregate([{"$match":{"note":"$out and $merge"}}])"#, false)]
    #[case::merge_objects(
        r#"db.o.aggregate([{"$project":{"m":{"$mergeObjects":["$a","$b"]}}}])"#,
        false
    )]
    #[case::outer(r#"db.o.aggregate([{"$project":{"$outer":1}}])"#, false)]
    fn aggregate_write_stages_are_found_by_decoded_key(#[case] input: &str, #[case] writes: bool) {
        let MongoCommand::Aggregate(aggregate) = parse(input).expect(input) else {
            panic!("expected aggregate: {input}");
        };
        assert_eq!(aggregate.writes, writes, "{input}");
    }

    #[rstest]
    #[case("db.stats()")]
    #[case("db.stats();")]
    #[case("dbStats")]
    #[case("dbStats;")]
    #[case("db.runCommand({ dbStats: 1 })")]
    #[case("db.runCommand({dbStats:1})")]
    #[case("db.runCommand({\"dbStats\": 1})")]
    #[case("db.runCommand(  {  \"dbStats\"  :  1  }  );")]
    fn stats_spellings(#[case] input: &str) {
        assert_eq!(parse(input), Ok(MongoCommand::Stats), "{input}");
    }

    #[rstest]
    #[case("db.stats(1)")]
    #[case("db.stats().x()")]
    #[case("db.runCommand({ dbStats: 1, scale: 1024 })")]
    #[case("db.runCommand({ dbStats: 2 })")]
    #[case("db.runCommand({ dbStats: 1.0 })")]
    #[case("db.runCommand({ ping: 1 })")]
    #[case("db.runCommand({ \"db Stats\": 1 })")]
    #[case("db.runCommand({ dbStatsX: 1 })")]
    #[case("db.runCommand({ dbStats: 1 }, {})")]
    #[case("db.runCommand()")]
    #[case("db.runCommand({ dbStats: 1 }).x")]
    #[case("db.dbStats()")]
    #[case("dbStats()")]
    fn stats_rejects_everything_else(#[case] input: &str) {
        assert!(parse(input).is_err(), "{input}");
    }

    #[test]
    fn shell_input_detection() {
        assert!(is_shell_input("db.a.find()"));
        assert!(is_shell_input(" dbStats; "));
        assert!(!is_shell_input("SELECT 1"));
        assert!(!is_shell_input("users"));
        assert!(!is_shell_input("dbStatsX"));
    }

    #[test]
    fn errors_never_echo_the_input() {
        let secret = "hunter2-secret";
        for input in [
            format!("db.c.find({{\"p\":\"{secret}\"}}).wat()"),
            format!("db.c.find({{\"p\":\"{secret}\"}}"),
            format!("db.c.find({{\"p\":\"{secret}\",}})"),
            format!("db.c.find({{\"p\":\"{secret}\"}},,)"),
            format!("db.{secret}.nope()"),
            format!("db.c.find({{\"p\":\"{secret}\",\"p\":1}})"),
        ] {
            let message = parse(&input).expect_err(&input).to_string();
            assert!(!message.contains(secret), "{message}");
        }
    }

    #[test]
    fn find_arguments_keep_spaces_and_strings() {
        let args = parse_find_arguments(r#"users {"name": "a b", "n": {"$gt": 1}} {"name": 1} 25"#)
            .unwrap();
        assert_eq!(args.collection, "users");
        assert_eq!(args.filter, Some(r#"{"name": "a b", "n": {"$gt": 1}}"#));
        assert_eq!(args.projection, Some(r#"{"name": 1}"#));
        assert_eq!(args.limit, Some(25));

        let args = parse_find_arguments("users").unwrap();
        assert_eq!(
            (args.filter, args.projection, args.limit),
            (None, None, None)
        );
        let args = parse_find_arguments(r#"users {"a":1} 5"#).unwrap();
        assert_eq!(
            (args.filter, args.projection, args.limit),
            (Some(r#"{"a":1}"#), None, Some(5))
        );
        let args = parse_find_arguments(r#"users {"s":"}  {"} "#).unwrap();
        assert_eq!(args.filter, Some(r#"{"s":"}  {"}"#));
    }

    #[rstest]
    #[case::empty("")]
    #[case::leftover(r#"users {"a":1} junk"#)]
    #[case::three_objects(r#"users {} {} {}"#)]
    #[case::zero_limit(r#"users {} 0"#)]
    #[case::negative_limit(r#"users {} -3"#)]
    #[case::huge_limit(r#"users {} 99999999999999999999"#)]
    #[case::limit_not_last(r#"users 5 {}"#)]
    #[case::bad_json(r#"users {"a":}"#)]
    #[case::unterminated(r#"users {"a":1"#)]
    #[case::bad_collection("us(ers")]
    fn find_arguments_reject(#[case] args: &str) {
        assert!(parse_find_arguments(args).is_err(), "{args}");
    }

    #[test]
    fn aggregate_arguments_take_the_rest_as_the_pipeline() {
        let (collection, pipeline, writes) =
            parse_aggregate_arguments(r#"orders [{"$match": {"a": "x y"}}, {"$limit": 2}]"#)
                .unwrap();
        assert_eq!(collection, "orders");
        assert_eq!(pipeline, r#"[{"$match": {"a": "x y"}}, {"$limit": 2}]"#);
        assert!(!writes);
        assert!(
            parse_aggregate_arguments(r#"orders [{"$out":"x"}]"#)
                .unwrap()
                .2
        );
        assert!(parse_aggregate_arguments("orders").is_err());
        assert!(parse_aggregate_arguments(r#"orders [{"$match":{}}] extra"#).is_err());
        assert!(parse_aggregate_arguments(r#"orders {"$match":{}}"#).is_err());
    }
}
