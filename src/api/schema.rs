//! Checks request bodies against API Gateway models, which are JSON Schema draft 4.
use serde_json::Value;

/// Returns what is wrong, in the words of AWS's detailed error.
pub fn check(schema: &Value, v: &Value, models: &dyn Fn(&str) -> Option<Value>, deep: u8) -> Vec<String> {
    let mut out = vec![];
    if deep > 40 {
        return out;
    }
    if let Some(r) = schema["$ref"].as_str() {
        // Another model by its URL, or a definition inside this one.
        return match r.rsplit('/').next().and_then(models) {
            Some(s) => check(&s, v, models, deep + 1),
            None => vec![format!("the model {r} was not found")],
        };
    }
    let kind = match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(n) if n.is_i64() || n.is_u64() => "integer",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    };
    let fits = |t: &Value| t == kind || (t == "number" && kind == "integer");
    let types = &schema["type"];
    if !types.is_null() && !fits(types) && !types.as_array().is_some_and(|a| a.iter().any(fits)) {
        out.push(format!("instance type ({kind}) does not match any allowed primitive type (allowed: {})", types.as_array().map_or_else(|| format!("[{types}]"), |a| Value::Array(a.clone()).to_string())));
        return out;
    }
    if schema["enum"].as_array().is_some_and(|e| !e.contains(v)) {
        out.push(format!("instance value ({v}) not found in enum (possible values: {})", schema["enum"]));
    }
    if let Some(n) = v.as_f64() {
        if schema["minimum"].as_f64().is_some_and(|m| n < m || (n == m && schema["exclusiveMinimum"] == true)) {
            out.push(format!("numeric instance is lower than the required minimum (minimum: {}, found: {v})", schema["minimum"]));
        }
        if schema["maximum"].as_f64().is_some_and(|m| n > m || (n == m && schema["exclusiveMaximum"] == true)) {
            out.push(format!("numeric instance is greater than the required maximum (maximum: {}, found: {v})", schema["maximum"]));
        }
    }
    if let Some(s) = v.as_str() {
        let n = s.chars().count() as u64;
        if schema["minLength"].as_u64().is_some_and(|m| n < m) {
            out.push(format!("string \"{s}\" is too short (length: {n}, required minimum: {})", schema["minLength"]));
        }
        if schema["maxLength"].as_u64().is_some_and(|m| n > m) {
            out.push(format!("string \"{s}\" is too long (length: {n}, maximum allowed: {})", schema["maxLength"]));
        }
        if let Some(p) = schema["pattern"].as_str() && regex_lite::Regex::new(p).is_ok_and(|r| !r.is_match(s)) {
            out.push(format!("ECMA 262 regex \"{p}\" does not match input string \"{s}\""));
        }
    }
    if let Some(a) = v.as_array() {
        if schema["minItems"].as_u64().is_some_and(|m| (a.len() as u64) < m) {
            out.push(format!("array is too short: must have at least {} elements but instance has {} elements", schema["minItems"], a.len()));
        }
        if schema["maxItems"].as_u64().is_some_and(|m| a.len() as u64 > m) {
            out.push(format!("array is too long: must have at most {} elements but instance has {} elements", schema["maxItems"], a.len()));
        }
        if schema["items"].is_object() {
            a.iter().for_each(|x| out.extend(check(&schema["items"], x, models, deep + 1)));
        }
    }
    if let Some(o) = v.as_object() {
        let lost: Vec<_> = schema["required"].as_array().into_iter().flatten().filter(|k| !o.contains_key(k.as_str().unwrap_or(""))).collect();
        if !lost.is_empty() {
            out.push(format!("object has missing required properties ({})", serde_json::json!(lost)));
        }
        for (k, x) in o {
            let p = &schema["properties"][k];
            if !p.is_null() {
                out.extend(check(p, x, models, deep + 1));
            } else if schema["additionalProperties"] == false {
                out.push(format!("object instance has properties which are not allowed by the schema: [\"{k}\"]"));
            } else if schema["additionalProperties"].is_object() {
                out.extend(check(&schema["additionalProperties"], x, models, deep + 1));
            }
        }
    }
    let good = |s: &&Value| check(s, v, models, deep + 1).is_empty();
    for s in schema["allOf"].as_array().into_iter().flatten() {
        out.extend(check(s, v, models, deep + 1));
    }
    if schema["anyOf"].as_array().is_some_and(|a| !a.iter().any(|s| good(&s))) {
        out.push("instance failed to match at least one required schema".into());
    }
    if schema["oneOf"].as_array().is_some_and(|a| a.iter().filter(good).count() != 1) {
        out.push("instance failed to match exactly one schema".into());
    }
    if schema["not"].is_object() && good(&&schema["not"]) {
        out.push("instance matched a schema which it should not have".into());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn schemas() {
        let s = json!({"type": "object", "required": ["a"], "properties": {"a": {"type": "integer", "minimum": 1}, "b": {"type": "array", "items": {"$ref": "x/Name"}}}, "additionalProperties": false});
        let n = |v: Value| check(&s, &v, &|m| (m == "Name").then(|| json!({"type": "string", "maxLength": 2})), 0).len();
        assert_eq!([n(json!({"a": 1, "b": ["x"]})), n(json!({})), n(json!({"a": 0, "b": ["xyz", 1], "c": 1})), n(json!([]))], [0, 1, 4, 1]);
    }
}
