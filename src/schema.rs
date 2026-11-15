//! Tool schemas in the subset of JSON Schema that every MCP client accepts.
//!
//! schemars writes draft 2020-12: `$schema`, `$defs` with `$ref`, enums as
//! `oneOf` of `const`s, optional fields as `type: [T, "null"]`, and Rust
//! integer formats like `uint`. Many clients pass tool schemas on to a model
//! API that only takes an OpenAPI-like subset, and refuse or mangle the rest,
//! so a tool the model can't call is as good as missing. [`portable`] rewrites
//! a schema into plain `type`, `properties`, `items`, `enum` and `required`.

use serde_json::{Map, Value};

/// Formats any JSON Schema consumer understands. Others, like schemars'
/// `uint`, are dropped; the `type` and `minimum` beside them stay.
const STANDARD_FORMATS: &[&str] = &["date-time", "date", "time", "duration", "email", "uri"];

/// Rewrites a tool's input schema in place into the portable subset.
pub fn portable(schema: &mut Map<String, Value>) {
    schema.remove("$schema");
    let defs = schema
        .remove("$defs")
        .or_else(|| schema.remove("definitions"))
        .and_then(|d| match d {
            Value::Object(m) => Some(m),
            _ => None,
        })
        .unwrap_or_default();
    rewrite(schema, &defs);
}

fn rewrite(node: &mut Map<String, Value>, defs: &Map<String, Value>) {
    // Inline a $ref, keeping what the referring property says about itself.
    if let Some(Value::String(r)) = node.remove("$ref") {
        let name = r.rsplit('/').next().unwrap_or_default();
        if let Some(Value::Object(def)) = defs.get(name) {
            for (k, v) in def {
                node.entry(k.clone()).or_insert_with(|| v.clone());
            }
        }
    }

    // An enum written as oneOf/anyOf of string consts becomes a plain enum.
    for key in ["oneOf", "anyOf"] {
        let Some(Value::Array(branches)) = node.get(key) else {
            continue;
        };
        let consts: Option<Vec<(Value, Option<String>)>> = branches
            .iter()
            .map(|b| {
                let c = b.get("const").filter(|c| c.is_string())?;
                let desc = b.get("description").and_then(Value::as_str);
                Some((c.clone(), desc.map(str::to_string)))
            })
            .collect();
        if let Some(consts) = consts.filter(|c| !c.is_empty()) {
            node.remove(key);
            let notes: Vec<String> = consts
                .iter()
                .filter_map(|(c, d)| Some(format!("{}: {}", c.as_str()?, d.as_ref()?)))
                .collect();
            if !notes.is_empty() && !node.contains_key("description") {
                node.insert("description".into(), Value::String(notes.join(" ")));
            }
            node.insert("type".into(), "string".into());
            node.insert(
                "enum".into(),
                Value::Array(consts.into_iter().map(|(c, _)| c).collect()),
            );
        }
    }

    // `type: [T, "null"]` is how schemars marks an Option. The field is
    // already left out of `required`, which is all a caller needs.
    if let Some(Value::Array(types)) = node.get("type") {
        let real: Vec<&Value> = types.iter().filter(|t| *t != "null").collect();
        if real.len() == 1 {
            let t = real[0].clone();
            node.insert("type".into(), t);
        }
    }

    // `#[serde(default)]` on an Option makes schemars write `default: null`,
    // which contradicts the single type above.
    if node.get("default").is_some_and(Value::is_null) {
        node.remove("default");
    }

    if let Some(Value::String(f)) = node.get("format") {
        if !STANDARD_FORMATS.contains(&f.as_str()) {
            node.remove("format");
        }
    }

    for (key, child) in node.iter_mut() {
        match (key.as_str(), child) {
            ("properties", Value::Object(props)) => {
                for prop in props.values_mut() {
                    if let Value::Object(p) = prop {
                        rewrite(p, defs);
                    }
                }
            }
            ("items" | "additionalProperties", Value::Object(sub)) => rewrite(sub, defs),
            ("oneOf" | "anyOf" | "allOf", Value::Array(subs)) => {
                for sub in subs {
                    if let Value::Object(s) = sub {
                        rewrite(s, defs);
                    }
                }
            }
            _ => {}
        }
    }
}

/// Every construct [`portable`] removes, found anywhere in `v`, as JSON
/// pointers. Empty means the schema is portable.
pub fn non_portable(v: &Value) -> Vec<String> {
    let mut found = Vec::new();
    walk(v, String::new(), &mut found);
    found
}

fn walk(v: &Value, at: String, found: &mut Vec<String>) {
    match v {
        Value::Object(m) => {
            for (k, child) in m {
                let here = format!("{at}/{k}");
                let bad = match k.as_str() {
                    "$schema" | "$ref" | "$defs" | "definitions" | "oneOf" | "anyOf" | "allOf"
                    | "const" => true,
                    "type" => !child.is_string(),
                    "default" => child.is_null(),
                    "format" => child
                        .as_str()
                        .is_none_or(|f| !STANDARD_FORMATS.contains(&f)),
                    _ => false,
                };
                if bad {
                    found.push(here.clone());
                }
                // Property names are data, not keywords: only their values are
                // schemas.
                if k == "properties" {
                    if let Value::Object(props) = child {
                        for (name, p) in props {
                            walk(p, format!("{here}/{name}"), found);
                        }
                    }
                } else {
                    walk(child, here, found);
                }
            }
        }
        Value::Array(a) => {
            for (i, child) in a.iter().enumerate() {
                walk(child, format!("{at}/{i}"), found);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn port(v: Value) -> Value {
        let Value::Object(mut m) = v else { panic!() };
        portable(&mut m);
        Value::Object(m)
    }

    #[test]
    fn query_logs_as_schemars_writes_it_becomes_portable() {
        // tools/list output of pythia 0.3.1, trimmed to one field of each kind.
        let got = port(json!({
            "$defs": {"Order": {"oneOf": [
                {"const": "backward", "description": "Newest lines first.", "type": "string"},
                {"const": "forward", "description": "Oldest lines first.", "type": "string"}
            ]}},
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "properties": {
                "direction": {"$ref": "#/$defs/Order", "description": "backward or forward."},
                "limit": {"default": null, "description": "Maximum lines.", "format": "uint",
                          "minimum": 0, "type": ["integer", "null"]},
                "query": {"description": "A LogQL query.", "type": "string"},
                "exclude": {"items": {"type": "string"}, "type": ["array", "null"]}
            },
            "required": ["query"],
            "type": "object"
        }));
        assert_eq!(
            got,
            json!({
                "properties": {
                    "direction": {"description": "backward or forward.", "type": "string",
                                  "enum": ["backward", "forward"]},
                    "limit": {"description": "Maximum lines.", "minimum": 0, "type": "integer"},
                    "query": {"description": "A LogQL query.", "type": "string"},
                    "exclude": {"items": {"type": "string"}, "type": "array"}
                },
                "required": ["query"],
                "type": "object"
            })
        );
        assert!(non_portable(&got).is_empty(), "{:?}", non_portable(&got));
    }

    #[test]
    fn an_enum_without_its_own_description_keeps_the_branch_descriptions() {
        let got = port(json!({
            "$defs": {"Order": {"oneOf": [
                {"const": "backward", "description": "Newest first."},
                {"const": "forward", "description": "Oldest first."}
            ]}},
            "properties": {"direction": {"$ref": "#/$defs/Order"}},
            "type": "object"
        }));
        assert_eq!(
            got["properties"]["direction"],
            json!({"description": "backward: Newest first. forward: Oldest first.",
                   "type": "string", "enum": ["backward", "forward"]})
        );
    }

    #[test]
    fn non_portable_names_what_it_finds() {
        let found = non_portable(&json!({
            "$schema": "x",
            "properties": {"a": {"type": ["string", "null"]}, "type": {"format": "uint"}}
        }));
        assert_eq!(
            found,
            ["/$schema", "/properties/a/type", "/properties/type/format"]
        );
    }
}
