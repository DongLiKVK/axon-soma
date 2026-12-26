//! Pure-Rust zero-dependency JSON Schema (Draft-7 subset) validator for `soma-core run`.

use serde_json::Value;

/// Maximum recursion depth allowed when validating nested JSON structures.
const MAX_SCHEMA_DEPTH: usize = 32;

/// Extracts a JSON [`Value`] from an assistant text output.
///
/// Accepts either raw JSON or a single fenced ` ```json ... ``` ` (or ` ``` ... ``` `) block.
pub fn extract_json_value(text: &str) -> Result<Value, String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err("assistant output is empty; expected JSON matching schema".to_string());
    }
    if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
        return Ok(val);
    }

    // Try extracting a fenced code block (prefer ```json).
    let mut search_from = 0usize;
    let mut fallback_block: Option<&str> = None;
    while let Some(rel_start) = trimmed[search_from..].find("```") {
        let fence_start = search_from + rel_start;
        let after_ticks = fence_start + 3;
        let Some(nl_rel) = trimmed[after_ticks..].find('\n') else {
            break;
        };
        let lang = trimmed[after_ticks..after_ticks + nl_rel]
            .trim()
            .to_ascii_lowercase();
        let body_start = after_ticks + nl_rel + 1;
        let Some(close_rel) = trimmed[body_start..].find("```") else {
            break;
        };
        let body = trimmed[body_start..body_start + close_rel].trim();
        search_from = body_start + close_rel + 3;
        if lang == "json" {
            return serde_json::from_str::<Value>(body)
                .map_err(|err| format!("failed to parse fenced ```json block: {err}"));
        }
        if fallback_block.is_none() && (body.starts_with('{') || body.starts_with('[')) {
            fallback_block = Some(body);
        }
    }

    if let Some(body) = fallback_block {
        return serde_json::from_str::<Value>(body)
            .map_err(|err| format!("failed to parse fenced JSON block: {err}"));
    }

    Err("output is not valid JSON and contains no fenced ```json block".to_string())
}

/// Validates `instance` against a Draft-7 subset `schema` object.
///
/// Returns a list of human-readable violation messages (empty when valid).
#[must_use]
pub fn validate_json_schema(schema: &Value, instance: &Value) -> Vec<String> {
    let mut errors = Vec::new();
    validate_node(schema, instance, "$", 0, &mut errors);
    errors
}

fn validate_node(
    schema: &Value,
    instance: &Value,
    path: &str,
    depth: usize,
    errors: &mut Vec<String>,
) {
    if depth > MAX_SCHEMA_DEPTH {
        errors.push(format!("{path}: exceeded max schema nesting depth"));
        return;
    }
    let Some(obj) = schema.as_object() else {
        if let Some(b) = schema.as_bool()
            && !b
        {
            errors.push(format!("{path}: schema forbids any value"));
        }
        return;
    };

    if let Some(enum_vals) = obj.get("enum").and_then(Value::as_array)
        && !enum_vals.iter().any(|allowed| allowed == instance)
    {
        errors.push(format!("{path}: value not in allowed enum set"));
    }

    if let Some(const_val) = obj.get("const")
        && const_val != instance
    {
        errors.push(format!("{path}: value does not match const {const_val}"));
    }

    if let Some(type_spec) = obj.get("type")
        && !matches_type_spec(type_spec, instance)
    {
        errors.push(format!(
            "{path}: expected type {type_spec}, got {}",
            json_type_name(instance)
        ));
        return;
    }

    match instance {
        Value::String(s) => {
            if let Some(min_len) = obj.get("minLength").and_then(Value::as_u64)
                && (s.chars().count() as u64) < min_len
            {
                errors.push(format!(
                    "{path}: string length {} < minLength {min_len}",
                    s.chars().count()
                ));
            }
            if let Some(max_len) = obj.get("maxLength").and_then(Value::as_u64)
                && (s.chars().count() as u64) > max_len
            {
                errors.push(format!(
                    "{path}: string length {} > maxLength {max_len}",
                    s.chars().count()
                ));
            }
        }
        Value::Number(n) => {
            if let Some(val) = n.as_f64() {
                if let Some(min) = obj.get("minimum").and_then(Value::as_f64)
                    && val < min
                {
                    errors.push(format!("{path}: number {val} < minimum {min}"));
                }
                if let Some(max) = obj.get("maximum").and_then(Value::as_f64)
                    && val > max
                {
                    errors.push(format!("{path}: number {val} > maximum {max}"));
                }
                if let Some(ex_min) = obj.get("exclusiveMinimum").and_then(Value::as_f64)
                    && val <= ex_min
                {
                    errors.push(format!("{path}: number {val} <= exclusiveMinimum {ex_min}"));
                }
                if let Some(ex_max) = obj.get("exclusiveMaximum").and_then(Value::as_f64)
                    && val >= ex_max
                {
                    errors.push(format!("{path}: number {val} >= exclusiveMaximum {ex_max}"));
                }
            }
        }
        Value::Array(items) => {
            if let Some(min_items) = obj.get("minItems").and_then(Value::as_u64)
                && (items.len() as u64) < min_items
            {
                errors.push(format!(
                    "{path}: array len {} < minItems {min_items}",
                    items.len()
                ));
            }
            if let Some(max_items) = obj.get("maxItems").and_then(Value::as_u64)
                && (items.len() as u64) > max_items
            {
                errors.push(format!(
                    "{path}: array len {} > maxItems {max_items}",
                    items.len()
                ));
            }
            if let Some(item_schema) = obj.get("items") {
                for (idx, item) in items.iter().enumerate() {
                    validate_node(
                        item_schema,
                        item,
                        &format!("{path}[{idx}]"),
                        depth + 1,
                        errors,
                    );
                }
            }
        }
        Value::Object(map) => {
            if let Some(required) = obj.get("required").and_then(Value::as_array) {
                for req_key in required.iter().filter_map(Value::as_str) {
                    if !map.contains_key(req_key) {
                        errors.push(format!("{path}: missing required property '{req_key}'"));
                    }
                }
            }
            let props = obj.get("properties").and_then(Value::as_object);
            if let Some(props_map) = props {
                for (k, prop_schema) in props_map {
                    if let Some(val) = map.get(k) {
                        validate_node(prop_schema, val, &format!("{path}.{k}"), depth + 1, errors);
                    }
                }
            }
            if let Some(additional) = obj.get("additionalProperties") {
                for (k, val) in map {
                    if props.is_some_and(|p| p.contains_key(k)) {
                        continue;
                    }
                    match additional {
                        Value::Bool(false) => {
                            errors.push(format!("{path}: unexpected additional property '{k}'"));
                        }
                        Value::Bool(true) => {}
                        sub_schema => {
                            validate_node(
                                sub_schema,
                                val,
                                &format!("{path}.{k}"),
                                depth + 1,
                                errors,
                            );
                        }
                    }
                }
            }
        }
        Value::Null | Value::Bool(_) => {}
    }

    if let Some(all_of) = obj.get("allOf").and_then(Value::as_array) {
        for sub in all_of {
            validate_node(sub, instance, path, depth + 1, errors);
        }
    }
    if let Some(any_of) = obj.get("anyOf").and_then(Value::as_array)
        && !any_of.is_empty()
    {
        let matched = any_of.iter().any(|sub| {
            let mut sub_errors = Vec::new();
            validate_node(sub, instance, path, depth + 1, &mut sub_errors);
            sub_errors.is_empty()
        });
        if !matched {
            errors.push(format!("{path}: value did not match any branch of anyOf"));
        }
    }
}

fn matches_type_spec(type_spec: &Value, instance: &Value) -> bool {
    match type_spec {
        Value::String(name) => matches_single_type(name, instance),
        Value::Array(list) => list
            .iter()
            .filter_map(Value::as_str)
            .any(|name| matches_single_type(name, instance)),
        _ => true,
    }
}

fn matches_single_type(name: &str, instance: &Value) -> bool {
    match name {
        "object" => instance.is_object(),
        "array" => instance.is_array(),
        "string" => instance.is_string(),
        "boolean" => instance.is_boolean(),
        "null" => instance.is_null(),
        "integer" => match instance {
            Value::Number(n) => {
                n.is_i64()
                    || n.is_u64()
                    || n.as_f64()
                        .is_some_and(|f| f.is_finite() && f.fract() == 0.0)
            }
            _ => false,
        },
        "number" => instance.is_number(),
        _ => true,
    }
}

fn json_type_name(val: &Value) -> &'static str {
    match val {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn validates_object_required_types_and_additional_properties() {
        let schema = json!({
            "type": "object",
            "required": ["summary", "risk_level", "issues"],
            "additionalProperties": false,
            "properties": {
                "summary": { "type": "string", "minLength": 1 },
                "risk_level": { "type": "string", "enum": ["low", "medium", "high"] },
                "issues": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "required": ["line", "message"],
                        "properties": {
                            "line": { "type": "integer", "minimum": 1 },
                            "message": { "type": "string" }
                        }
                    }
                }
            }
        });

        let ok = json!({
            "summary": "No critical defects.",
            "risk_level": "low",
            "issues": [{ "line": 12, "message": "unused variable" }]
        });
        assert!(validate_json_schema(&schema, &ok).is_empty());

        let bad = json!({
            "summary": "",
            "risk_level": "extreme",
            "issues": [{ "line": 0 }],
            "extra": true
        });
        let errs = validate_json_schema(&schema, &bad);
        assert!(errs.iter().any(|e| e.contains("minLength")));
        assert!(errs.iter().any(|e| e.contains("enum")));
        assert!(errs.iter().any(|e| e.contains("minimum")));
        assert!(
            errs.iter()
                .any(|e| e.contains("missing required property 'message'"))
        );
        assert!(
            errs.iter()
                .any(|e| e.contains("additional property 'extra'"))
        );
    }

    #[test]
    fn extracts_raw_and_fenced_json() {
        assert_eq!(
            extract_json_value(r#"{"ok":true}"#).unwrap(),
            json!({"ok": true})
        );
        let fenced = "Here is the report:\n```json\n{\"ok\": true, \"count\": 2}\n```\nDone.";
        assert_eq!(
            extract_json_value(fenced).unwrap(),
            json!({"ok": true, "count": 2})
        );
        assert!(extract_json_value("plain text only").is_err());
    }
}
