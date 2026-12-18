//! JSON data display implementation using the unified complex display system

use crate::complex_display::{
    ComplexDataDisplay, ComplexDataMetadata, ComplexDataParser, ComplexDisplayConfig,
};
use crate::json_text::{JsonNode, quoted};

/// JSON display adapter for the unified display system
pub struct JsonDisplayAdapter {
    pub value: JsonNode,
    pub raw_json: String,
}

impl JsonDisplayAdapter {
    /// Numbers are kept as written (see [`JsonNode`]).
    pub fn new(raw_json: String) -> Result<Self, serde_json::Error> {
        let value = JsonNode::parse(&raw_json)?;
        Ok(Self { value, raw_json })
    }

    /// Count total number of elements/fields recursively
    fn count_elements(&self, value: &JsonNode) -> usize {
        match value {
            JsonNode::Object(map) => {
                1 + map
                    .iter()
                    .map(|(_, v)| v)
                    .map(|v| self.count_elements(v))
                    .sum::<usize>()
            }
            JsonNode::Array(arr) => 1 + arr.iter().map(|v| self.count_elements(v)).sum::<usize>(),
            _ => 1,
        }
    }

    /// Calculate maximum depth of nested structure
    fn calculate_depth(&self, value: &JsonNode) -> usize {
        match value {
            JsonNode::Object(map) => {
                if map.is_empty() {
                    1
                } else {
                    1 + map
                        .iter()
                        .map(|(_, v)| v)
                        .map(|v| self.calculate_depth(v))
                        .max()
                        .unwrap_or(0)
                }
            }
            JsonNode::Array(arr) => {
                if arr.is_empty() {
                    1
                } else {
                    1 + arr
                        .iter()
                        .map(|v| self.calculate_depth(v))
                        .max()
                        .unwrap_or(0)
                }
            }
            _ => 1,
        }
    }

    /// Check if structure has nested objects/arrays
    fn has_nested_structures(&self, value: &JsonNode) -> bool {
        match value {
            JsonNode::Object(map) => map.iter().map(|(_, v)| v).any(|v| v.is_container()),
            JsonNode::Array(arr) => arr.iter().any(|v| v.is_container()),
            _ => false,
        }
    }

    /// Get schema information about the JSON structure
    fn get_schema_info(&self) -> String {
        match &self.value {
            JsonNode::Object(map) => {
                let fields: Vec<String> = map.iter().map(|(k, _)| k).take(5).cloned().collect();
                let field_summary = if map.len() > 5 {
                    format!("{}, ... ({} total)", fields.join(", "), map.len())
                } else {
                    fields.join(", ")
                };
                format!("Object {{ {field_summary} }}")
            }
            JsonNode::Array(arr) => {
                if arr.is_empty() {
                    "Array[]".to_string()
                } else {
                    let first_type = &arr[0].kind();
                    format!("Array[{}; {}]", first_type, arr.len())
                }
            }
            other => other.kind().to_string(),
        }
    }

    /// Format JSON with indentation
    fn format_pretty_json(&self, value: &JsonNode, indent: usize, max_width: usize) -> String {
        let indent_str = "  ".repeat(indent);
        let next_indent_str = "  ".repeat(indent + 1);

        match value {
            JsonNode::Object(map) => {
                if map.is_empty() {
                    "{}".to_string()
                } else if map.len() == 1 && !self.has_nested_structures(value) {
                    // Inline small objects
                    let (key, val) = map.iter().next().unwrap();
                    format!(
                        "{{ {}: {} }}",
                        quoted(key),
                        self.format_pretty_json(val, 0, max_width)
                    )
                } else {
                    let mut result = "{\n".to_string();
                    let items: Vec<_> = map.iter().collect();
                    for (i, (key, val)) in items.iter().enumerate() {
                        result.push_str(&format!(
                            "{}{}: {}",
                            next_indent_str,
                            quoted(key),
                            self.format_pretty_json(val, indent + 1, max_width)
                        ));
                        if i < items.len() - 1 {
                            result.push(',');
                        }
                        result.push('\n');
                    }
                    result.push_str(&format!("{indent_str}}}"));
                    result
                }
            }
            JsonNode::Array(arr) => {
                if arr.is_empty() {
                    "[]".to_string()
                } else if arr.len() <= 3 && !self.has_nested_structures(value) {
                    // Inline small arrays
                    let items: Vec<String> = arr
                        .iter()
                        .map(|v| self.format_pretty_json(v, 0, max_width))
                        .collect();
                    format!("[{}]", items.join(", "))
                } else {
                    let mut result = "[\n".to_string();
                    for (i, item) in arr.iter().enumerate() {
                        result.push_str(&format!(
                            "{}{}",
                            next_indent_str,
                            self.format_pretty_json(item, indent + 1, max_width)
                        ));
                        if i < arr.len() - 1 {
                            result.push(',');
                        }
                        result.push('\n');
                    }
                    result.push_str(&format!("{indent_str}]"));
                    result
                }
            }
            scalar => scalar.to_string(),
        }
    }
}

impl ComplexDataDisplay for JsonDisplayAdapter {
    fn metadata(&self) -> ComplexDataMetadata {
        ComplexDataMetadata {
            data_type: "json".to_string(),
            size: self.count_elements(&self.value),
            depth: Some(self.calculate_depth(&self.value)),
            has_nested: self.has_nested_structures(&self.value),
            schema_info: Some(self.get_schema_info()),
        }
    }

    fn format_full(&self, config: &ComplexDisplayConfig) -> String {
        let metadata = self.metadata();
        let mut result = String::new();

        if config.show_dimensions {
            result.push_str(&format!(
                "JSON ({} elements, depth {}):\n",
                metadata.size,
                metadata.depth.unwrap_or(0)
            ));
        }

        if config.json_pretty_print {
            result.push_str(&self.format_pretty_json(&self.value, 0, config.max_width));
        } else {
            // Use compact JSON formatting
            result.push_str(&self.value.to_string());
        }
        result
    }

    fn format_truncated(&self, config: &ComplexDisplayConfig) -> String {
        let metadata = self.metadata();

        // For large structures, show abbreviated version
        if metadata.size > config.truncation_length {
            match &self.value {
                JsonNode::Object(map) => {
                    let shown_keys: Vec<_> = map
                        .iter()
                        .map(|(k, _)| k)
                        .take(config.truncation_length)
                        .collect();
                    let remaining = map.len().saturating_sub(config.truncation_length);

                    let mut result = "{ ".to_string();
                    for (i, key) in shown_keys.iter().enumerate() {
                        if i > 0 {
                            result.push_str(", ");
                        }
                        result.push_str(&format!("\"{key}\": ..."));
                    }
                    if remaining > 0 {
                        result.push_str(&format!(", ... {remaining} more"));
                    }
                    result.push_str(" }");

                    if config.show_dimensions {
                        result.push_str(&format!(" (size: {})", metadata.size));
                    }
                    result
                }
                JsonNode::Array(arr) => {
                    let shown: Vec<String> = arr
                        .iter()
                        .take(config.truncation_length)
                        .map(|v| match v {
                            JsonNode::Object(_) => "{...}".to_string(),
                            JsonNode::Array(_) => "[...]".to_string(),
                            _ => v.to_string(),
                        })
                        .collect();

                    let remaining = arr.len().saturating_sub(config.truncation_length);
                    let mut result = format!("[{}", shown.join(", "));

                    if remaining > 0 {
                        result.push_str(&format!(", ... {remaining} more"));
                    }
                    result.push(']');

                    if config.show_dimensions {
                        result.push_str(&format!(" (size: {})", arr.len()));
                    }
                    result
                }
                _ => {
                    // For primitive values, just show them
                    let formatted = self.value.to_string();
                    if formatted.len() > 50 {
                        format!(
                            "{}... (truncated)",
                            crate::complex_display::truncate_str_bytes(&formatted, 47)
                        )
                    } else {
                        formatted
                    }
                }
            }
        } else {
            self.format_full(config)
        }
    }

    fn format_summary(&self, _config: &ComplexDisplayConfig) -> String {
        let metadata = self.metadata();

        let type_info = match &self.value {
            JsonNode::Object(map) => {
                let _field_types = map
                    .iter()
                    .map(|(_, v)| v)
                    .map(|v| v.kind())
                    .collect::<std::collections::HashSet<_>>();

                format!("Object with {} fields", map.len())
            }
            JsonNode::Array(arr) => {
                let element_types = arr
                    .iter()
                    .map(|v| v.kind())
                    .collect::<std::collections::HashSet<_>>();

                format!(
                    "Array[{}] with {} elements",
                    element_types.into_iter().collect::<Vec<_>>().join("|"),
                    arr.len()
                )
            }
            _ => self.value.to_string(),
        };

        format!(
            "JSON: {} | Size: {} elements | Depth: {} | Schema: {}",
            type_info,
            metadata.size,
            metadata.depth.unwrap_or(0),
            metadata
                .schema_info
                .unwrap_or_else(|| "Unknown".to_string())
        )
    }

    fn format_viz(&self, config: &ComplexDisplayConfig) -> String {
        let _metadata = self.metadata();

        // Create a simple tree-like visualization
        match &self.value {
            JsonNode::Object(map) => {
                let mut lines = vec!["JSON Object:".to_string()];
                for (key, value) in map.iter().take(config.viz_width / 4) {
                    let value_desc = match value {
                        JsonNode::Object(inner) => format!("Object({} fields)", inner.len()),
                        JsonNode::Array(inner) => format!("Array[{}]", inner.len()),
                        JsonNode::String(s) => {
                            format!(
                                "\"{}\"",
                                if s.len() > 20 {
                                    crate::complex_display::truncate_str_bytes(s, 17)
                                } else {
                                    s
                                }
                            )
                        }
                        scalar => scalar.to_string(),
                    };
                    lines.push(format!("  {key}: {value_desc}"));
                }
                if map.len() > config.viz_width / 4 {
                    lines.push(format!(
                        "  ... {} more fields",
                        map.len() - config.viz_width / 4
                    ));
                }
                lines.join("\n")
            }
            JsonNode::Array(arr) => {
                let mut lines = vec![format!("JSON Array[{}]:", arr.len())];
                for (i, value) in arr.iter().take(config.viz_width / 6).enumerate() {
                    let value_desc = match value {
                        JsonNode::Object(inner) => format!("Object({} fields)", inner.len()),
                        JsonNode::Array(inner) => format!("Array[{}]", inner.len()),
                        JsonNode::String(s) => {
                            format!(
                                "\"{}\"",
                                if s.len() > 15 {
                                    crate::complex_display::truncate_str_bytes(s, 12)
                                } else {
                                    s
                                }
                            )
                        }
                        scalar => scalar.to_string(),
                    };
                    lines.push(format!("  [{i}]: {value_desc}"));
                }
                if arr.len() > config.viz_width / 6 {
                    lines.push(format!(
                        "  ... {} more elements",
                        arr.len() - config.viz_width / 6
                    ));
                }
                lines.join("\n")
            }
            _ => format!("JSON Value: {}", self.value),
        }
    }
}

impl ComplexDataParser<JsonDisplayAdapter> for JsonDisplayAdapter {
    type Error = serde_json::Error;

    fn parse(raw_data: &str) -> Result<JsonDisplayAdapter, Self::Error> {
        JsonDisplayAdapter::new(raw_data.to_string())
    }

    fn validate(raw_data: &str) -> bool {
        JsonNode::parse(raw_data).is_ok()
    }

    fn schema_info(raw_data: &str) -> Option<String> {
        if let Ok(value) = JsonNode::parse(raw_data) {
            let adapter = JsonDisplayAdapter {
                value,
                raw_json: raw_data.to_string(),
            };
            Some(adapter.get_schema_info())
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::complex_display::ComplexDisplayConfig;

    #[test]
    fn test_json_object_display() {
        let json_str = r#"{"name": "John", "age": 30, "city": "New York"}"#;
        let adapter = JsonDisplayAdapter::new(json_str.to_string()).unwrap();
        let config = ComplexDisplayConfig::default();

        // Test metadata
        let metadata = adapter.metadata();
        assert_eq!(metadata.data_type, "json");
        assert_eq!(metadata.size, 4); // Object + 3 fields
        assert!(metadata.schema_info.is_some());

        // Test different formats
        let full = adapter.format_full(&config);
        assert!(full.contains("John"));
        assert!(full.contains("30"));

        let summary = adapter.format_summary(&config);
        assert!(summary.contains("Object with 3 fields"));
        assert!(summary.contains("Size: 4 elements"));
    }

    #[test]
    fn test_json_array_display() {
        let json_str = r#"[1, 2, {"nested": true}, "string"]"#;
        let adapter = JsonDisplayAdapter::new(json_str.to_string()).unwrap();
        let config = ComplexDisplayConfig::default();

        let metadata = adapter.metadata();
        assert_eq!(metadata.data_type, "json");
        assert!(metadata.has_nested);

        let viz = adapter.format_viz(&config);
        assert!(viz.contains("JSON Array"));
        assert!(viz.contains("[0]:"));
    }

    #[test]
    fn test_json_truncation() {
        let json_str = r#"{"a": 1, "b": 2, "c": 3, "d": 4, "e": 5, "f": 6}"#;
        let adapter = JsonDisplayAdapter::new(json_str.to_string()).unwrap();
        let config = ComplexDisplayConfig {
            truncation_length: 3,
            show_dimensions: true,
            ..Default::default()
        };

        let truncated = adapter.format_truncated(&config);
        assert!(truncated.contains("more"));
        assert!(truncated.contains("size:"));
    }

    #[test]
    fn test_json_full_formatting() {
        let json_str = r#"{"user": {"name": "Alice", "details": {"age": 25}}}"#;
        let adapter = JsonDisplayAdapter::new(json_str.to_string()).unwrap();
        let config = ComplexDisplayConfig {
            show_dimensions: true,
            ..Default::default()
        };

        let full = adapter.format_full(&config);
        assert!(full.contains("JSON ("));
        assert!(full.contains("elements"));
        assert!(full.contains("depth"));
        assert!(full.contains("Alice"));
    }

    #[rstest::rstest]
    #[case::compact(false)]
    #[case::pretty(true)]
    fn numbers_and_strings_are_shown_as_written(#[case] json_pretty_print: bool) {
        let json = r#"{"big": 12345678901234567890123, "price": 1.10, "q\"k": "say \"hi\""}"#;
        let adapter = JsonDisplayAdapter::new(json.to_string()).unwrap();
        let config = ComplexDisplayConfig {
            json_pretty_print,
            show_dimensions: false,
            ..Default::default()
        };
        let shown = adapter.format_full(&config);
        assert!(shown.contains("12345678901234567890123"), "{shown}");
        assert!(shown.contains("1.10"), "{shown}");
        assert!(shown.contains(r#""q\"k""#), "{shown}");
        assert!(shown.contains(r#""say \"hi\"""#), "{shown}");
    }
}
