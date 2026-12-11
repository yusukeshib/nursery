//! The data model schema (`nursery ui schema`, `x-data-model`) against the
//! `$` the engine really builds.
//!
//! An engine on a fake transport lists the recorded sessions, opens a
//! read-only pi session whose output is the recorded pi sessions (plus a few
//! records of the kinds they lack), loads its earlier output, asks for a
//! Stop, fails an action, and opens a process with its Log and Screen
//! views. Every `$` along the way must fit the schema's shape: no key the
//! schema lacks, no value of another type, no item kind it does not know.
//! And every key and item kind of the schema must show up somewhere, except
//! the keys the window adds (`input`, `ui`, `deck.new_session`,
//! `deck.rename`, `deck.update`). So the schema cannot drift from the engine unnoticed.

mod common;

use std::collections::{BTreeMap, BTreeSet};

use common::engine_states;
use nursery_core::ui::data::{Shape, shape};
use serde_json::{Value, json};

/// The keys of `$` the window sets, not the engine.
const CLIENT_KEYS: [&str; 5] = [
    "$.input",
    "$.ui",
    "$.deck.new_session",
    "$.deck.rename",
    "$.deck.update",
];

/// Where a value or a schema key is: `$.a.b`, `[]` for list items,
/// `<kind>` for an item kind.
type At = String;

#[derive(Default)]
struct Compare {
    errors: Vec<String>,
    /// Per object of the schema reached: its keys, and the keys seen.
    objects: BTreeMap<At, (BTreeSet<String>, BTreeSet<String>)>,
    /// Per list of kinds reached: its kinds, and the kinds seen.
    kinds: BTreeMap<At, (BTreeSet<String>, BTreeSet<String>)>,
}

fn json_type(v: &Value) -> &'static str {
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

impl Compare {
    fn value(&mut self, shape: &Shape, v: &Value, at: &str) {
        if v.is_null() {
            return; // optional values are null
        }
        // A list item of one of these kinds.
        let variants = shape.variants("*");
        let kinded = matches!(shape, Shape::Union(_) | Shape::Object { kind: Some(_), .. })
            && variants
                .iter()
                .all(|s| matches!(s, Shape::Object { kind: Some(_), .. }));
        if kinded {
            let kinds: BTreeSet<String> = variants
                .iter()
                .filter_map(|s| match s {
                    Shape::Object { kind: Some(k), .. } => Some(k.clone()),
                    _ => None,
                })
                .collect();
            let kind = v.get("kind").and_then(Value::as_str).unwrap_or_default();
            let entry = self.kinds.entry(at.to_owned()).or_default();
            entry.0.extend(kinds);
            entry.1.insert(kind.to_owned());
            match shape.variants(kind).first() {
                Some(Shape::Object { fields, .. }) if !kind.is_empty() => {
                    let variant = Shape::Object {
                        kind: None,
                        fields: fields.clone(),
                    };
                    self.value(&variant, v, &format!("{at}<{kind}>"));
                }
                _ => self.errors.push(format!(
                    "{at}: kind `{kind}` is in `$` but not in the schema"
                )),
            }
            return;
        }
        match shape {
            Shape::Any => {}
            Shape::Leaf(types) => {
                let ty = json_type(v);
                let fits = types.contains(ty) || (ty == "integer" && types.contains("number"));
                if !fits {
                    self.errors
                        .push(format!("{at} is {ty} in `$`; the schema says {types:?}"));
                }
            }
            Shape::Object { fields, .. } => {
                let Some(o) = v.as_object() else {
                    return self.errors.push(format!(
                        "{at} is {} in `$`; the schema says object",
                        json_type(v)
                    ));
                };
                let entry = self.objects.entry(at.to_owned()).or_default();
                entry.0.extend(fields.keys().cloned());
                entry.1.extend(o.keys().cloned());
                for (k, x) in o {
                    match fields.get(k) {
                        Some(s) => self.value(s, x, &format!("{at}.{k}")),
                        None => self
                            .errors
                            .push(format!("{at}.{k} is in `$` but not in the schema")),
                    }
                }
            }
            Shape::Map(inner) => match v.as_object() {
                Some(o) => o
                    .values()
                    .for_each(|x| self.value(inner, x, &format!("{at}.*"))),
                None => self.errors.push(format!("{at} is not an object in `$`")),
            },
            Shape::Array(inner) => match v.as_array() {
                Some(a) => a
                    .iter()
                    .for_each(|x| self.value(inner, x, &format!("{at}[]"))),
                None => self.errors.push(format!("{at} is not a list in `$`")),
            },
            Shape::Union(_) => self
                .errors
                .push(format!("{at}: a union without kinds in the schema")),
        }
    }

    /// Schema keys and kinds `$` never had.
    fn unseen(&mut self) {
        for (at, (schema, seen)) in &self.objects {
            for k in schema.difference(seen) {
                let key = format!("{at}.{k}");
                if !CLIENT_KEYS.contains(&key.as_str()) {
                    self.errors
                        .push(format!("{key} is in the schema but never in `$`"));
                }
            }
        }
        for (at, (schema, seen)) in &self.kinds {
            for k in schema.difference(seen) {
                self.errors.push(format!(
                    "{at}: kind `{k}` is in the schema but never in `$`"
                ));
            }
        }
    }
}

#[test]
fn the_schema_matches_the_data_model() {
    let mut c = Compare::default();
    for d in engine_states() {
        c.value(shape(), &d, "$");
    }
    c.unseen();
    c.errors.sort();
    c.errors.dedup();
    assert!(
        c.errors.is_empty(),
        "the data model schema (ui/data.rs) and `$` differ:\n{}",
        c.errors.join("\n")
    );
    // Every list of kinds was reached, with each of its kinds.
    let kinds = |at: &str| c.kinds.get(at).map(|(_, seen)| seen.len());
    assert_eq!(kinds("$.current.items[]"), Some(9));
    assert_eq!(kinds("$.sessions[]"), Some(2));
    assert_eq!(kinds("$.log.lines[]"), Some(1));
}

/// The comparison itself: a key the schema lacks, a value of another type,
/// an unknown item kind and a schema key never produced are all found.
#[test]
fn the_comparison_finds_drift() {
    let mut good = engine_states().pop().unwrap();
    let mut c = Compare::default();
    good["session"]["can_stopp"] = json!(true);
    good["session"]["offset"] = json!("12");
    good["sessions"][0]["kind"] = json!("hologram");
    good["deck"].as_object_mut().unwrap().remove("busy");
    c.value(shape(), &good, "$");
    c.unseen();
    let has = |text: &str| {
        assert!(
            c.errors.iter().any(|e| e.contains(text)),
            "{text} not in {:#?}",
            c.errors
        )
    };
    has("$.session.can_stopp is in `$` but not in the schema");
    has("$.session.offset is string in `$`");
    has("$.sessions[]: kind `hologram` is in `$` but not in the schema");
    has("$.deck.busy is in the schema but never in `$`");
}
