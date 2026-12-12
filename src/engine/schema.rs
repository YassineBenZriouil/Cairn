//! Collection schemas: a strict, documented subset of JSON Schema.
//!
//! Supported keywords: `type` (string or array of: `object`, `array`, `string`,
//! `number`, `integer`, `boolean`, `null`), `properties`, `required`,
//! `additionalProperties` (boolean or schema), `items`, `enum`, `const`,
//! `minLength`, `maxLength`, `pattern`, `format` (`email`, `date-time`, `date`,
//! `uri`, `uuid`), `minimum`, `maximum`, `exclusiveMinimum`, `exclusiveMaximum`,
//! `minItems`, `maxItems`, `uniqueItems`, plus the annotations `title`,
//! `description`, `default`, `examples`, `$comment`.
//!
//! Unknown keywords are rejected when the schema is saved, so a typo can never
//! silently disable validation.

use regex::Regex;
use serde_json::{Value, json};

const TYPES: &[&str] = &[
    "object", "array", "string", "number", "integer", "boolean", "null",
];
const FORMATS: &[&str] = &["email", "date-time", "date", "uri", "uuid"];
const ANNOTATIONS: &[&str] = &["title", "description", "default", "examples", "$comment"];
const MAX_DEPTH: usize = 32;
const MAX_ERRORS: usize = 50;

/// Check that `schema` uses only supported keywords with well-formed values.
pub fn check(schema: &Value) -> Result<(), String> {
    check_at(schema, "#", 0)
}

fn check_at(schema: &Value, at: &str, depth: usize) -> Result<(), String> {
    if depth > MAX_DEPTH {
        return Err(format!("{at}: schema nests deeper than {MAX_DEPTH} levels"));
    }
    let obj = schema
        .as_object()
        .ok_or_else(|| format!("{at}: a schema must be a JSON object"))?;
    for (k, v) in obj {
        let here = format!("{at}/{k}");
        match k.as_str() {
            "type" => {
                let names: Vec<&Value> = match v {
                    Value::String(_) => vec![v],
                    Value::Array(a) if !a.is_empty() => a.iter().collect(),
                    _ => {
                        return Err(format!(
                            "{here}: must be a type name or a non-empty array of them"
                        ));
                    }
                };
                for n in names {
                    match n.as_str() {
                        Some(t) if TYPES.contains(&t) => {}
                        _ => {
                            return Err(format!(
                                "{here}: unknown type {n}; use one of {}",
                                TYPES.join(", ")
                            ));
                        }
                    }
                }
            }
            "properties" => {
                let props = v
                    .as_object()
                    .ok_or_else(|| format!("{here}: must be an object"))?;
                for (name, sub) in props {
                    check_at(sub, &format!("{here}/{name}"), depth + 1)?;
                }
            }
            "required" => {
                let ok = v
                    .as_array()
                    .map(|a| a.iter().all(Value::is_string))
                    .unwrap_or(false);
                if !ok {
                    return Err(format!("{here}: must be an array of property names"));
                }
            }
            "additionalProperties" => match v {
                Value::Bool(_) => {}
                Value::Object(_) => check_at(v, &here, depth + 1)?,
                _ => return Err(format!("{here}: must be a boolean or a schema")),
            },
            "items" => check_at(v, &here, depth + 1)?,
            "enum" => {
                if !v.as_array().map(|a| !a.is_empty()).unwrap_or(false) {
                    return Err(format!("{here}: must be a non-empty array"));
                }
            }
            "const" => {}
            "minLength" | "maxLength" | "minItems" | "maxItems" => {
                if v.as_u64().is_none() {
                    return Err(format!("{here}: must be a non-negative integer"));
                }
            }
            "minimum" | "maximum" | "exclusiveMinimum" | "exclusiveMaximum" => {
                if !v.is_number() {
                    return Err(format!("{here}: must be a number"));
                }
            }
            "uniqueItems" => {
                if !v.is_boolean() {
                    return Err(format!("{here}: must be a boolean"));
                }
            }
            "pattern" => {
                let p = v
                    .as_str()
                    .ok_or_else(|| format!("{here}: must be a string"))?;
                if p.len() > 512 {
                    return Err(format!("{here}: pattern longer than 512 characters"));
                }
                Regex::new(p).map_err(|e| format!("{here}: invalid regular expression: {e}"))?;
            }
            "format" => match v.as_str() {
                Some(f) if FORMATS.contains(&f) => {}
                _ => {
                    return Err(format!(
                        "{here}: unsupported format; use one of {}",
                        FORMATS.join(", ")
                    ));
                }
            },
            k if ANNOTATIONS.contains(&k) => {}
            other => return Err(format!("{at}: unsupported keyword '{other}'")),
        }
    }
    Ok(())
}

/// Validate `value` against a schema that passed [`check`].
/// Returns a list of `{ "path": "/a/0/b", "message": "..." }` problems; empty if valid.
pub fn validate(schema: &Value, value: &Value) -> Vec<Value> {
    let mut errors = Vec::new();
    validate_at(schema, value, "", &mut errors);
    errors
}

fn push(errors: &mut Vec<Value>, path: &str, message: String) {
    if errors.len() < MAX_ERRORS {
        errors
            .push(json!({ "path": if path.is_empty() { "/" } else { path }, "message": message }));
    }
}

fn type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(n) if n.is_i64() || n.is_u64() => "integer",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn type_matches(expected: &str, v: &Value) -> bool {
    match expected {
        "integer" => match v {
            Value::Number(n) => {
                n.is_i64() || n.is_u64() || n.as_f64().map(|f| f.fract() == 0.0).unwrap_or(false)
            }
            _ => false,
        },
        "number" => v.is_number(),
        other => type_name(v) == other,
    }
}

fn validate_at(schema: &Value, value: &Value, path: &str, errors: &mut Vec<Value>) {
    let Some(s) = schema.as_object() else { return };

    if let Some(t) = s.get("type") {
        let allowed: Vec<&str> = match t {
            Value::String(x) => vec![x.as_str()],
            Value::Array(a) => a.iter().filter_map(Value::as_str).collect(),
            _ => vec![],
        };
        if !allowed.iter().any(|a| type_matches(a, value)) {
            push(
                errors,
                path,
                format!(
                    "expected {}, got {}",
                    allowed.join(" or "),
                    type_name(value)
                ),
            );
            return;
        }
    }
    if let Some(Value::Array(options)) = s.get("enum")
        && !options.contains(value)
    {
        push(
            errors,
            path,
            "value is not one of the allowed values".into(),
        );
    }
    if let Some(c) = s.get("const")
        && c != value
    {
        push(errors, path, format!("value must be {c}"));
    }

    match value {
        Value::String(text) => {
            let len = text.chars().count() as u64;
            if let Some(min) = s.get("minLength").and_then(Value::as_u64)
                && len < min
            {
                push(errors, path, format!("must be at least {min} characters"));
            }
            if let Some(max) = s.get("maxLength").and_then(Value::as_u64)
                && len > max
            {
                push(errors, path, format!("must be at most {max} characters"));
            }
            if let Some(p) = s.get("pattern").and_then(Value::as_str)
                && let Ok(re) = Regex::new(p)
                && !re.is_match(text)
            {
                push(errors, path, format!("must match the pattern {p}"));
            }
            if let Some(f) = s.get("format").and_then(Value::as_str)
                && !format_ok(f, text)
            {
                push(errors, path, format!("must be a valid {f}"));
            }
        }
        Value::Number(n) => {
            let x = n.as_f64().unwrap_or(0.0);
            let bound = |k: &str| s.get(k).and_then(Value::as_f64);
            if let Some(m) = bound("minimum").filter(|m| x < *m) {
                push(errors, path, format!("must be >= {m}"));
            }
            if let Some(m) = bound("maximum").filter(|m| x > *m) {
                push(errors, path, format!("must be <= {m}"));
            }
            if let Some(m) = bound("exclusiveMinimum").filter(|m| x <= *m) {
                push(errors, path, format!("must be > {m}"));
            }
            if let Some(m) = bound("exclusiveMaximum").filter(|m| x >= *m) {
                push(errors, path, format!("must be < {m}"));
            }
        }
        Value::Array(items) => {
            if let Some(min) = s.get("minItems").and_then(Value::as_u64)
                && (items.len() as u64) < min
            {
                push(errors, path, format!("must have at least {min} items"));
            }
            if let Some(max) = s.get("maxItems").and_then(Value::as_u64)
                && (items.len() as u64) > max
            {
                push(errors, path, format!("must have at most {max} items"));
            }
            if s.get("uniqueItems").and_then(Value::as_bool) == Some(true) {
                for (i, a) in items.iter().enumerate() {
                    if items[..i].contains(a) {
                        push(errors, &format!("{path}/{i}"), "duplicate item".into());
                    }
                }
            }
            if let Some(item_schema) = s.get("items") {
                for (i, item) in items.iter().enumerate() {
                    validate_at(item_schema, item, &format!("{path}/{i}"), errors);
                }
            }
        }
        Value::Object(map) => {
            if let Some(Value::Array(req)) = s.get("required") {
                for r in req.iter().filter_map(Value::as_str) {
                    if !map.contains_key(r) {
                        push(
                            errors,
                            &format!("{path}/{}", escape(r)),
                            "is required".into(),
                        );
                    }
                }
            }
            let props = s.get("properties").and_then(Value::as_object);
            for (k, v) in map {
                let child = format!("{path}/{}", escape(k));
                match props.and_then(|p| p.get(k)) {
                    Some(sub) => validate_at(sub, v, &child, errors),
                    None => match s.get("additionalProperties") {
                        Some(Value::Bool(false)) => {
                            push(errors, &child, "is not an allowed property".into())
                        }
                        Some(sub @ Value::Object(_)) => validate_at(sub, v, &child, errors),
                        _ => {}
                    },
                }
            }
        }
        _ => {}
    }
}

/// JSON Pointer escaping.
fn escape(key: &str) -> String {
    key.replace('~', "~0").replace('/', "~1")
}

fn format_ok(format: &str, s: &str) -> bool {
    match format {
        "email" => {
            let mut parts = s.splitn(2, '@');
            let (local, domain) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
            !local.is_empty()
                && domain.contains('.')
                && !domain.starts_with('.')
                && !domain.ends_with('.')
                && !s.chars().any(char::is_whitespace)
        }
        "date-time" => chrono::DateTime::parse_from_rfc3339(s).is_ok(),
        "date" => chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").is_ok(),
        "uri" => {
            let Some((scheme, rest)) = s.split_once(':') else {
                return false;
            };
            !scheme.is_empty()
                && scheme.chars().next().unwrap().is_ascii_alphabetic()
                && scheme
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c))
                && !rest.is_empty()
                && !s.chars().any(char::is_whitespace)
        }
        "uuid" => {
            let b = s.as_bytes();
            b.len() == 36
                && b.iter().enumerate().all(|(i, c)| match i {
                    8 | 13 | 18 | 23 => *c == b'-',
                    _ => c.is_ascii_hexdigit(),
                })
        }
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user_schema() -> Value {
        json!({
            "type": "object",
            "required": ["email", "age"],
            "additionalProperties": false,
            "properties": {
                "email": { "type": "string", "format": "email" },
                "age": { "type": "integer", "minimum": 0, "maximum": 150 },
                "role": { "enum": ["admin", "member"] },
                "tags": { "type": "array", "items": { "type": "string", "maxLength": 10 }, "uniqueItems": true },
                "nickname": { "type": ["string", "null"], "pattern": "^[a-z]+$" }
            }
        })
    }

    #[test]
    fn accepts_valid() {
        check(&user_schema()).unwrap();
        let ok = json!({ "email": "a@b.co", "age": 30, "role": "admin", "tags": ["x"], "nickname": null });
        assert!(validate(&user_schema(), &ok).is_empty());
    }

    #[test]
    fn reports_every_problem_with_paths() {
        let bad = json!({ "email": "nope", "age": 3.5, "role": "boss", "tags": ["x", "x", "waytoolongtag"], "extra": 1 });
        let errs = validate(&user_schema(), &bad);
        let paths: Vec<&str> = errs.iter().map(|e| e["path"].as_str().unwrap()).collect();
        for p in ["/email", "/age", "/role", "/tags/1", "/tags/2", "/extra"] {
            assert!(paths.contains(&p), "missing {p} in {paths:?}");
        }
        let missing = validate(&user_schema(), &json!({}));
        assert_eq!(missing.len(), 2);
    }

    #[test]
    fn integer_accepts_whole_floats() {
        assert!(validate(&json!({"type": "integer"}), &json!(2.0)).is_empty());
        assert!(!validate(&json!({"type": "integer"}), &json!(2.5)).is_empty());
    }

    #[test]
    fn rejects_unknown_keywords_and_bad_values() {
        assert!(
            check(&json!({ "type": "object", "propertiez": {} }))
                .unwrap_err()
                .contains("propertiez")
        );
        assert!(check(&json!({ "type": "text" })).is_err());
        assert!(check(&json!({ "pattern": "(" })).is_err());
        assert!(check(&json!({ "properties": { "a": { "minLength": -1 } } })).is_err());
        assert!(check(&json!({ "format": "phone" })).is_err());
        assert!(check(&json!("string")).is_err());
    }

    #[test]
    fn formats() {
        assert!(format_ok("uuid", "123e4567-e89b-12d3-a456-426614174000"));
        assert!(!format_ok("uuid", "123e4567e89b12d3a456426614174000"));
        assert!(format_ok("date-time", "2026-01-02T03:04:05Z"));
        assert!(!format_ok("date-time", "2026-01-02"));
        assert!(format_ok("date", "2026-01-02"));
        assert!(format_ok("uri", "https://example.com/x"));
        assert!(!format_ok("uri", "not a uri"));
    }
}
