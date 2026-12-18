//! JSON read without changing what it says.
//!
//! `serde_json::Value` keeps a number as an `i64`, a `u64` or an `f64`, so a
//! value a database sent as `12345678901234567890123` comes back as
//! `1.2345678901234568e+22`, and `1.10` as `1.1`. A [`JsonNode`] keeps every
//! number as the text it was written with, and keeps every member of an
//! object, duplicates included, in the order it was written. serde_json still
//! does the parsing (through `RawValue`), so the accepted syntax is the same.

use serde::de::{Deserializer, MapAccess, Visitor};
use serde_json::value::RawValue;
use std::fmt;

/// How deeply arrays and objects may nest.
pub const MAX_DEPTH: usize = 128;

/// One JSON value, numbers kept as written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JsonNode {
    Null,
    Bool(bool),
    /// The number exactly as it was written (`1.10`, `1e2`, `-0`).
    Number(String),
    String(String),
    Array(Vec<JsonNode>),
    /// Members in the order written; a repeated key is kept.
    Object(Vec<(String, JsonNode)>),
}

impl JsonNode {
    /// Parses one JSON document. The syntax is serde_json's; nesting deeper
    /// than [`MAX_DEPTH`] (serde_json's own limit for a `Value`) is an error.
    pub fn parse(text: &str) -> Result<Self, serde_json::Error> {
        let raw: &RawValue = serde_json::from_str(text)?;
        Self::from_raw(raw)
    }

    /// The node for one already-parsed value.
    pub fn from_raw(raw: &RawValue) -> Result<Self, serde_json::Error> {
        Self::from_raw_at(raw, 0)
    }

    fn from_raw_at(raw: &RawValue, depth: usize) -> Result<Self, serde_json::Error> {
        let text = raw.get().trim();
        // `RawValue` skips a value without serde_json's depth check, so this
        // walk, which recurses, enforces it
        if depth >= MAX_DEPTH && matches!(text.as_bytes().first(), Some(b'{' | b'[')) {
            return Err(serde::de::Error::custom("recursion limit exceeded"));
        }
        Ok(match text.as_bytes().first() {
            Some(b'{') => {
                let Members(members) = serde_json::from_str(text)?;
                JsonNode::Object(
                    members
                        .into_iter()
                        .map(|(key, value)| Ok((key, Self::from_raw_at(value, depth + 1)?)))
                        .collect::<Result<_, serde_json::Error>>()?,
                )
            }
            Some(b'[') => {
                let items: Vec<&RawValue> = serde_json::from_str(text)?;
                JsonNode::Array(
                    items
                        .into_iter()
                        .map(|item| Self::from_raw_at(item, depth + 1))
                        .collect::<Result<_, _>>()?,
                )
            }
            Some(b'"') => JsonNode::String(serde_json::from_str(text)?),
            Some(b't') => JsonNode::Bool(true),
            Some(b'f') => JsonNode::Bool(false),
            Some(b'n') => JsonNode::Null,
            _ => JsonNode::Number(text.to_string()),
        })
    }

    /// The JSON type name shown in summaries.
    pub fn kind(&self) -> &'static str {
        match self {
            JsonNode::Null => "Null",
            JsonNode::Bool(_) => "Boolean",
            JsonNode::Number(_) => "Number",
            JsonNode::String(_) => "String",
            JsonNode::Array(_) => "Array",
            JsonNode::Object(_) => "Object",
        }
    }

    pub fn is_container(&self) -> bool {
        matches!(self, JsonNode::Array(_) | JsonNode::Object(_))
    }
}

/// Writes `text` as a JSON string literal.
pub fn quoted(text: &str) -> String {
    serde_json::to_string(text).unwrap_or_else(|_| format!("\"{text}\""))
}

/// Compact JSON, numbers as written.
impl fmt::Display for JsonNode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            JsonNode::Null => f.write_str("null"),
            JsonNode::Bool(b) => write!(f, "{b}"),
            JsonNode::Number(n) => f.write_str(n),
            JsonNode::String(s) => f.write_str(&quoted(s)),
            JsonNode::Array(items) => {
                f.write_str("[")?;
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        f.write_str(",")?;
                    }
                    write!(f, "{item}")?;
                }
                f.write_str("]")
            }
            JsonNode::Object(members) => {
                f.write_str("{")?;
                for (i, (key, value)) in members.iter().enumerate() {
                    if i > 0 {
                        f.write_str(",")?;
                    }
                    write!(f, "{}:{value}", quoted(key))?;
                }
                f.write_str("}")
            }
        }
    }
}

/// An object's members, in order, duplicates kept.
struct Members<'a>(Vec<(String, &'a RawValue)>);

impl<'de: 'a, 'a> serde::Deserialize<'de> for Members<'a> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct MembersVisitor<'a>(std::marker::PhantomData<&'a ()>);

        impl<'de: 'a, 'a> Visitor<'de> for MembersVisitor<'a> {
            type Value = Members<'a>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut members = Vec::new();
                while let Some(member) = map.next_entry::<String, &'de RawValue>()? {
                    members.push(member);
                }
                Ok(Members(members))
            }
        }

        deserializer.deserialize_map(MembersVisitor(std::marker::PhantomData))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    #[rstest]
    #[case::big_integer("12345678901234567890123", "12345678901234567890123")]
    #[case::trailing_zero("1.10", "1.10")]
    #[case::exponent("1e2", "1e2")]
    #[case::negative_zero("-0", "-0")]
    #[case::long_fraction(
        "0.1000000000000000055511151231257827",
        "0.1000000000000000055511151231257827"
    )]
    #[case::nested(
        r#"{"a": [1.50, {"b": 99999999999999999999}], "c": null}"#,
        r#"{"a":[1.50,{"b":99999999999999999999}],"c":null}"#
    )]
    #[case::member_order_kept(r#"{"z": 1, "a": 2}"#, r#"{"z":1,"a":2}"#)]
    #[case::duplicate_keys_kept(r#"{"a": 1, "a": 2}"#, r#"{"a":1,"a":2}"#)]
    #[case::escapes(r#"{"q\"k": "line\nbreak é"}"#, r#"{"q\"k":"line\nbreak é"}"#)]
    #[case::literals(" [true, false, null] ", "[true,false,null]")]
    #[case::empty_containers(r#"{"a": {}, "b": []}"#, r#"{"a":{},"b":[]}"#)]
    fn numbers_and_members_come_back_as_written(#[case] input: &str, #[case] compact: &str) {
        assert_eq!(JsonNode::parse(input).unwrap().to_string(), compact);
    }

    #[rstest]
    #[case::trailing_text("1 2")]
    #[case::unclosed("{\"a\": 1")]
    #[case::bare_word("nope")]
    #[case::empty("")]
    fn invalid_json_is_an_error(#[case] input: &str) {
        assert!(JsonNode::parse(input).is_err());
    }

    #[test]
    fn nesting_past_the_limit_is_an_error_not_a_stack_overflow() {
        let nested = |depth: usize| format!("{}{}", "[".repeat(depth), "]".repeat(depth));
        assert!(JsonNode::parse(&nested(MAX_DEPTH)).is_ok());
        assert!(JsonNode::parse(&nested(MAX_DEPTH + 1)).is_err());
        assert!(JsonNode::parse(&nested(100_000)).is_err());
    }
}
