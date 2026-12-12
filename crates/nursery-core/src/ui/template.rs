//! Templates: how list items render, and which template an item takes.

use serde_json::Value;

use super::data::type_field;
use super::path::{self, Scope};
use super::{Node, TemplateMatch};

/// A checked template: its `layout` renders once per matching item, with
/// `item` bound to it.
#[derive(Debug, Clone, PartialEq)]
pub struct Template {
    pub name: String,
    pub matcher: TemplateMatch,
    pub layout: Node,
}

/// The first template matching `item`, if any. `scope` is the data with
/// the live `$.input` (as every other binding sees them); a `when` sees it
/// with `item` bound.
pub fn select_template<'a>(
    templates: &'a [Template],
    item: &Value,
    scope: Scope<'_>,
) -> Option<&'a Template> {
    let kind = item.get("kind").and_then(Value::as_str).unwrap_or("");
    templates.iter().find(|t| {
        let m = &t.matcher;
        (m.kind == "*" || m.kind == kind)
            && m.record_type.as_ref().is_none_or(|ty| {
                let actual = type_field(kind)
                    .and_then(|f| item.get(f))
                    .and_then(Value::as_str);
                actual == Some(ty.as_str())
            })
            && m.when
                .as_ref()
                .is_none_or(|w| path::condition(w, scope.with_item(item)))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::check;
    use serde_json::json;

    #[test]
    fn template_selection() {
        let text = r#"{"version": 1, "layout": {"id": "r", "type": "column"}, "templates": [
            {"name": "queue", "match": {"kind": "raw", "type": "queue_update"}, "layout": {"id": "q", "type": "text", "text": "queue"}},
            {"name": "mine", "match": {"kind": "tool", "type": "my_tool"}, "layout": {"id": "b", "type": "text", "text": "{{ item.summary }}"}},
            {"name": "tool", "match": {"kind": "tool"}, "layout": {"id": "t", "type": "text", "text": "{{ item.tool_name }}"}},
            {"name": "error", "match": {"kind": "assistant", "when": "item.error"}, "layout": {"id": "e", "type": "text", "text": "{{ item.error }}"}},
            {"name": "assistant", "match": {"kind": "assistant"}, "layout": {"id": "a", "type": "markdown", "text": "{{ item.text }}"}},
            {"name": "any", "match": {"kind": "*"}, "layout": {"id": "z", "type": "raw_json", "value": "item"}}
        ]}"#;
        let c = check(text);
        assert!(c.ok(), "{:#?}", c.issues);
        let t = c.definition.unwrap().templates;
        let data = json!({});
        let scope = Scope::new(&data);
        let name = |item: Value| select_template(&t, &item, scope).map(|t| t.name.clone());
        assert_eq!(
            name(json!({"kind": "raw", "type": "queue_update"})).as_deref(),
            Some("queue")
        );
        assert_eq!(
            name(json!({"kind": "raw", "type": "other"})).as_deref(),
            Some("any")
        );
        // Tool items match `type` against the tool name.
        assert_eq!(
            name(json!({"kind": "tool", "tool_name": "my_tool"})).as_deref(),
            Some("mine")
        );
        assert_eq!(
            name(json!({"kind": "tool", "tool_name": "bash"})).as_deref(),
            Some("tool")
        );
        // `type` is the tool name for tools: another field does not count.
        assert_eq!(
            name(json!({"kind": "tool", "type": "my_tool", "tool_name": "bash"})).as_deref(),
            Some("tool")
        );
        assert_eq!(
            name(json!({"kind": "assistant", "error": "boom"})).as_deref(),
            Some("error")
        );
        assert_eq!(
            name(json!({"kind": "assistant", "error": null})).as_deref(),
            Some("assistant")
        );
        assert_eq!(
            select_template(&t[..2], &json!({"kind": "user"}), scope),
            None
        );
    }

    #[test]
    fn when_sees_the_live_inputs() {
        let text = r#"{"version": 1, "layout": {"id": "r", "type": "column", "children": [
            {"id": "x", "type": "textarea"}
        ]}, "templates": [
            {"name": "typed", "match": {"kind": "user", "when": "$.input.x"}, "layout": {"id": "a", "type": "text", "text": "typed"}},
            {"name": "user", "match": {"kind": "user"}, "layout": {"id": "b", "type": "text", "text": "user"}}
        ]}"#;
        let c = check(text);
        assert!(c.ok(), "{:#?}", c.issues);
        let t = c.definition.unwrap().templates;
        // The data model holds no inputs: the window adds them.
        let data = json!({"input": {}});
        let input = json!({"x": "hello"});
        let item = json!({"kind": "user"});
        let name = |scope| select_template(&t, &item, scope).map(|t| t.name.as_str());
        assert_eq!(name(Scope::new(&data).with_input(&input)), Some("typed"));
        assert_eq!(name(Scope::new(&data)), Some("user"));
    }
}
