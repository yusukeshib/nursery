//! UI definition files: model, validation, bindings and template selection.
//!
//! A definition is JSON:
//!
//! ```json
//! { "version": 1, "layout": { "id": "root", "type": "column", "children": [...] },
//!   "templates": [ { "name": "user", "match": { "kind": "user" }, "layout": {...} } ] }
//! ```
//!
//! Everything here is pure; the app interprets the checked [`Definition`].

pub mod action;
pub mod markdown;
pub mod model;
pub mod path;
pub mod uses;

use std::collections::HashSet;

use schemars::{JsonSchema, schema_for};
use serde::Serialize;
use serde_json::{Map, Value, json};

pub use model::*;
use path::{Path, Root, Scope};
pub use uses::DataUses;

/// The built-in default definition.
pub const DEFAULT_DEFINITION: &str = include_str!("default.json");

/// Top-level names under `$`.
pub const DATA_ROOTS: &[&str] = &[
    "session", "current", "input", "sessions", "hosts", "deck", "ui", "filter", "log", "screen",
];

/// Primitive types known to this build.
pub const PRIMITIVES: &[&str] = &[
    "row",
    "column",
    "scroll",
    "sheet",
    "text",
    "icon",
    "markdown",
    "virtual_list",
    "textarea",
    "button",
    "menu_button",
    "raw_json",
    "images",
    "select",
    "pressable",
    "collapsible",
];

const CONTAINERS: &[&str] = &[
    "row",
    "column",
    "scroll",
    "sheet",
    "pressable",
    "collapsible",
];

/// Which action takes which arguments (besides `name`).
const ACTION_ARGS: &[(&str, &[&str])] = &[
    ("send_prompt", &["input"]),
    ("abort", &[]),
    ("send_rpc", &["rpc"]),
    ("open_session", &["host", "session"]),
    ("stop_session", &["host", "session"]),
    ("new_session", &["host", "cwd"]),
    ("begin_new_session", &["host"]),
    ("cancel_new_session", &[]),
    ("begin_rename", &["host", "session"]),
    ("cancel_rename", &[]),
    ("rename_session", &["host", "session", "value"]),
    ("toggle_host", &["value"]),
    ("set_filter", &["field", "value"]),
    ("toggle_filter", &["field", "value"]),
    ("reset_filter", &[]),
    ("set_view", &["value"]),
];

#[derive(Debug, Clone, PartialEq)]
pub struct Definition {
    pub layout: Node,
    pub templates: Vec<Template>,
    /// The optional raw fields of `$` its bindings read (the engine leaves
    /// the others out).
    pub uses: DataUses,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Template {
    pub name: String,
    pub matcher: TemplateMatch,
    pub layout: Node,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Node {
    /// Stable id: keeps focus, input text and scroll across reloads.
    pub id: String,
    /// JSON pointer of the node in the definition file.
    pub pointer: String,
    /// Condition (`path` / `!path`); the node renders only while it holds.
    pub visible: Option<String>,
    pub kind: NodeKind,
    pub children: Vec<Node>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum NodeKind {
    Row(ContainerProps),
    Column(ContainerProps),
    Scroll(ContainerProps),
    Sheet(SheetProps),
    Text(TextProps),
    Icon(IconProps),
    Markdown(MarkdownProps),
    VirtualList(VirtualListProps),
    Textarea(TextareaProps),
    Button(ButtonProps),
    MenuButton(MenuButtonProps),
    RawJson(RawJsonProps),
    Images(ImagesProps),
    Select(SelectProps),
    Pressable(PressableProps),
    Collapsible(CollapsibleProps),
    /// Unknown primitive or action: renders as a placeholder.
    Unsupported {
        type_name: String,
        reason: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    /// The definition is rejected.
    Error,
    /// The definition loads; the node renders as a placeholder.
    Warning,
}

/// One validation finding.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Issue {
    pub severity: Severity,
    /// JSON pointer (RFC 6901) into the definition file.
    pub pointer: String,
    pub message: String,
    /// What would have been valid here.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected: Option<String>,
}

/// Result of [`check`].
#[derive(Debug, Clone, PartialEq)]
pub struct Checked {
    /// Present when there are no errors (warnings allowed).
    pub definition: Option<Definition>,
    pub issues: Vec<Issue>,
}

impl Checked {
    pub fn ok(&self) -> bool {
        self.definition.is_some()
    }
    pub fn errors(&self) -> impl Iterator<Item = &Issue> {
        self.issues.iter().filter(|i| i.severity == Severity::Error)
    }
    /// Machine-readable report (`nursery ui check --json`).
    pub fn to_json(&self) -> Value {
        json!({
            "ok": self.ok(),
            "errors": self.issues.iter().filter(|i| i.severity == Severity::Error).collect::<Vec<_>>(),
            "warnings": self.issues.iter().filter(|i| i.severity == Severity::Warning).collect::<Vec<_>>(),
        })
    }
}

fn escape(token: &str) -> String {
    token.replace('~', "~0").replace('/', "~1")
}

struct Checker {
    issues: Vec<Issue>,
    uses: DataUses,
}

/// Where a node tree lives: the main layout (no `item`) or a template.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Ctx {
    Layout,
    Template,
}

impl Checker {
    /// A prop that is shown as written: `{{ path }}` in it would appear
    /// literally.
    fn static_text(&mut self, pointer: &str, text: &str) {
        if text.contains("{{") {
            self.error(
                pointer,
                "this text is not interpolated; `{{ path }}` would show literally",
                Some("plain text".into()),
            );
        }
    }

    fn error(&mut self, pointer: &str, message: impl Into<String>, expected: Option<String>) {
        self.issues.push(Issue {
            severity: Severity::Error,
            pointer: pointer.to_owned(),
            message: message.into(),
            expected,
        });
    }
    fn warning(&mut self, pointer: &str, message: impl Into<String>, expected: Option<String>) {
        self.issues.push(Issue {
            severity: Severity::Warning,
            pointer: pointer.to_owned(),
            message: message.into(),
            expected,
        });
    }

    /// Checks a path; `whole`: its value is shown or copied as a whole (see
    /// [`DataUses`]).
    fn check_path(&mut self, ptr: &str, p: &Path, ctx: Ctx, whole: bool) {
        self.uses.note(p, whole);
        match p.root {
            Root::Item if ctx == Ctx::Layout => self.error(
                ptr,
                "`item` is only available inside templates",
                Some(format!(
                    "a path starting with `$.` ({})",
                    DATA_ROOTS.join(", ")
                )),
            ),
            Root::Data => match p.first_key() {
                Some(k) if DATA_ROOTS.contains(&k) => {}
                other => self.error(
                    ptr,
                    format!("unknown data root `{}`", other.unwrap_or("")),
                    Some(
                        DATA_ROOTS
                            .iter()
                            .map(|r| format!("$.{r}"))
                            .collect::<Vec<_>>()
                            .join(", "),
                    ),
                ),
            },
            _ => {}
        }
    }

    fn path(&mut self, ptr: &str, s: &str, ctx: Ctx, whole: bool) {
        match Path::parse(s) {
            Ok(p) => self.check_path(ptr, &p, ctx, whole),
            Err(e) => self.error(
                ptr,
                e,
                Some("a path like `$.current.items` or `item.text`".into()),
            ),
        }
    }

    fn condition(&mut self, ptr: &str, s: &str, ctx: Ctx) {
        match path::parse_condition(s) {
            Ok((_, p)) => self.check_path(ptr, &p, ctx, false),
            Err(e) => self.error(ptr, e, Some("`path` or `!path`".into())),
        }
    }

    fn template_string(&mut self, ptr: &str, s: &str, ctx: Ctx) {
        match path::parse_template(s) {
            Ok(pieces) => {
                for p in pieces {
                    if let path::Piece::Path(p) = p {
                        self.check_path(ptr, &p, ctx, true);
                    }
                }
            }
            Err(e) => self.error(ptr, e, Some("text with `{{ path }}` placeholders".into())),
        }
    }

    /// Notes what a `{{ path }}` text that is not validated reads (see
    /// [`DataUses`]).
    fn note_template(&mut self, s: &str) {
        for piece in path::parse_template(s).unwrap_or_default() {
            if let path::Piece::Path(p) = piece {
                self.uses.note(&p, true);
            }
        }
    }

    /// Returns false when the action is unknown (the node becomes a placeholder).
    fn action(&mut self, ptr: &str, a: &ActionSpec, ctx: Ctx) -> bool {
        let name = a.name();
        if !ACTIONS.contains(&name) {
            self.warning(
                &format!(
                    "{ptr}{}",
                    if matches!(a, ActionSpec::Full(_)) {
                        "/name"
                    } else {
                        ""
                    }
                ),
                format!("unknown action `{name}`; the node renders as unsupported"),
                Some(ACTIONS.join(", ")),
            );
            return false;
        }
        if let Some(call) = a.call() {
            let allowed = ACTION_ARGS
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, args)| *args)
                .unwrap_or_default();
            let given = [
                ("input", call.input.is_some()),
                ("rpc", call.rpc.is_some()),
                ("host", call.host.is_some()),
                ("session", call.session.is_some()),
                ("cwd", call.cwd.is_some()),
                ("field", call.field.is_some()),
                ("value", call.value.is_some()),
            ];
            for (arg, present) in given {
                if present && !allowed.contains(&arg) {
                    self.error(
                        &format!("{ptr}/{arg}"),
                        format!("`{name}` takes no `{arg}`"),
                        Some(if allowed.is_empty() {
                            "no arguments".to_owned()
                        } else {
                            allowed.join(", ")
                        }),
                    );
                }
            }
            for (arg, value) in [
                ("host", &call.host),
                ("session", &call.session),
                ("cwd", &call.cwd),
                ("value", &call.value),
            ] {
                if let Some(v) = value {
                    self.template_string(&format!("{ptr}/{arg}"), v, ctx);
                }
            }
            if name == "new_session" && call.host.is_none() {
                self.error(
                    ptr,
                    "new_session needs a `host`",
                    Some("\"host\": \"{{ $.input.<select id> }}\" or a host name".into()),
                );
            }
            if call.host.is_some()
                && call.session.is_none()
                && !matches!(name, "new_session" | "begin_new_session")
            {
                self.error(
                    &format!("{ptr}/host"),
                    format!("`host` without `session` has no effect on `{name}`"),
                    Some("`session` with `host`, or neither (use the item)".into()),
                );
            }
        } else if name == "new_session" {
            self.error(
                ptr,
                "new_session needs a `host`",
                Some(r#"{"name": "new_session", "host": "...", "cwd": "..."}"#.into()),
            );
        }
        self.filter_and_view_args(ptr, name, a.call());
        if name == "send_rpc" {
            match a.rpc() {
                Some(Value::Object(o)) if o.get("type").is_some_and(Value::is_string) => {
                    self.rpc_strings(&format!("{ptr}/rpc"), &Value::Object(o.clone()), ctx);
                }
                _ => self.error(
                    &format!("{ptr}/rpc"),
                    "send_rpc needs an `rpc` object with a string `type`",
                    Some(r#"{"type": "<pi command>", ...}"#.into()),
                ),
            }
        }
        true
    }

    /// `set_filter` / `toggle_filter` need a known literal `field` (and a
    /// `value` where it matters); `set_view` needs a view.
    fn filter_and_view_args(&mut self, ptr: &str, name: &str, call: Option<&ActionCall>) {
        let field = call.and_then(|c| c.field.as_deref());
        let value = call.and_then(|c| c.value.as_deref());
        match name {
            "set_filter" | "toggle_filter" => {
                let fields = crate::filter::FILTER_FIELDS;
                let Some(field) = field else {
                    self.error(
                        ptr,
                        format!("{name} needs a `field`"),
                        Some(fields.join(", ")),
                    );
                    return;
                };
                if !fields.contains(&field) {
                    self.error(
                        &format!("{ptr}/field"),
                        format!("unknown filter field `{field}`"),
                        Some(fields.join(", ")),
                    );
                    return;
                }
                let needs_value = match name {
                    "set_filter" => true,
                    _ => matches!(field, "kinds" | "hosts"),
                };
                if needs_value && value.is_none() {
                    self.error(
                        ptr,
                        format!("{name} `{field}` needs a `value`"),
                        Some("\"value\": \"...\" ({{ path }} interpolation)".into()),
                    );
                }
                if name == "toggle_filter" && matches!(field, "query" | "namespace") {
                    self.error(
                        &format!("{ptr}/field"),
                        format!("`{field}` is text and cannot be toggled"),
                        Some("running_only, kinds, hosts (or set_filter)".into()),
                    );
                }
            }
            "set_view" => match value {
                None => self.error(ptr, "set_view needs a `value`", Some(VIEWS.join(", "))),
                Some(v) if !v.contains("{{") && !VIEWS.contains(&v) => self.error(
                    &format!("{ptr}/value"),
                    format!("unknown view `{v}`"),
                    Some(VIEWS.join(", ")),
                ),
                Some(_) => {}
            },
            _ => {}
        }
    }

    fn rpc_strings(&mut self, ptr: &str, v: &Value, ctx: Ctx) {
        match v {
            Value::String(s) => self.template_string(ptr, s, ctx),
            Value::Array(a) => {
                for (i, x) in a.iter().enumerate() {
                    self.rpc_strings(&format!("{ptr}/{i}"), x, ctx);
                }
            }
            Value::Object(o) => {
                for (k, x) in o {
                    self.rpc_strings(&format!("{ptr}/{}", escape(k)), x, ctx);
                }
            }
            _ => {}
        }
    }

    /// Checks the `resizable` prop of the container `ty` at `ptr`.
    fn resizable(&mut self, ptr: &str, ty: &str, width: Option<Px>, r: &Resizable, ctx: Ctx) {
        let at = format!("{ptr}/resizable");
        if ty == "scroll" {
            self.error(
                &at,
                "`resizable` is only for `row` and `column`",
                Some("a `row` or `column` with a fixed `width`".into()),
            );
        }
        if ctx == Ctx::Template {
            self.error(
                &at,
                "`resizable` cannot be used inside a template",
                Some("a container in `layout`".into()),
            );
        }
        if !(r.min.is_finite() && r.max.is_finite() && r.min > 0. && r.min <= r.max) {
            self.error(
                &at,
                format!("invalid limits: min {} and max {}", r.min, r.max),
                Some("0 < min <= max".into()),
            );
        }
        match width {
            None => self.error(
                &at,
                "`resizable` needs a fixed `width`",
                Some(format!("`width` between {} and {}", r.min, r.max)),
            ),
            Some(w) if !(r.min <= w && w <= r.max) => self.error(
                &format!("{ptr}/width"),
                format!("width {w} is outside `resizable` ({} to {})", r.min, r.max),
                Some(format!("min <= width <= max ({} to {})", r.min, r.max)),
            ),
            Some(_) => {}
        }
    }

    fn props<T: serde::de::DeserializeOwned + JsonSchema>(
        &mut self,
        ptr: &str,
        ty: &str,
        props: &Map<String, Value>,
    ) -> Option<T> {
        match serde_json::from_value::<T>(Value::Object(props.clone())) {
            Ok(v) => Some(v),
            Err(e) => {
                let msg = e.to_string();
                let allowed = prop_names::<T>();
                let field = msg
                    .split('`')
                    .nth(1)
                    .filter(|f| msg.starts_with("unknown field") || props.contains_key(*f));
                let pointer = match field {
                    Some(f) if props.contains_key(f) => format!("{ptr}/{}", escape(f)),
                    _ => ptr.to_owned(),
                };
                self.error(
                    &pointer,
                    format!("invalid props for `{ty}`: {msg}"),
                    Some(format!(
                        "props of `{ty}`: {} (plus id, type, visible{})",
                        allowed.join(", "),
                        if CONTAINERS.contains(&ty) {
                            ", children"
                        } else {
                            ""
                        }
                    )),
                );
                None
            }
        }
    }

    fn node(&mut self, ptr: &str, v: &Value, ctx: Ctx, ids: &mut HashSet<String>) -> Option<Node> {
        let Some(obj) = v.as_object() else {
            self.error(
                ptr,
                "a node must be an object",
                Some("{\"id\": ..., \"type\": ...}".into()),
            );
            return None;
        };
        let id = match obj.get("id") {
            Some(Value::String(s)) if !s.is_empty() => {
                if !ids.insert(s.clone()) {
                    self.error(
                        &format!("{ptr}/id"),
                        format!("duplicate id `{s}`"),
                        Some("an id unique in this layout or template".into()),
                    );
                }
                Some(s.clone())
            }
            Some(_) => {
                self.error(
                    &format!("{ptr}/id"),
                    "id must be a non-empty string",
                    Some("a stable string id".into()),
                );
                None
            }
            None => {
                self.error(
                    ptr,
                    "missing required `id`",
                    Some("a stable string id".into()),
                );
                None
            }
        };
        let ty = match obj.get("type") {
            Some(Value::String(s)) => Some(s.clone()),
            _ => {
                self.error(
                    &format!("{ptr}/type"),
                    "missing or non-string `type`",
                    Some(PRIMITIVES.join(", ")),
                );
                None
            }
        };
        let visible = match obj.get("visible") {
            None => None,
            Some(Value::String(s)) => {
                self.condition(&format!("{ptr}/visible"), s, ctx);
                Some(s.clone())
            }
            Some(_) => {
                self.error(
                    &format!("{ptr}/visible"),
                    "visible must be a string condition",
                    Some("`path` or `!path`".into()),
                );
                None
            }
        };
        let ty = ty?;
        let mut props: Map<String, Value> = obj.clone();
        for k in ["id", "type", "visible", "children"] {
            props.remove(k);
        }
        let mut children = Vec::new();
        if let Some(c) = obj.get("children") {
            if !CONTAINERS.contains(&ty.as_str()) && PRIMITIVES.contains(&ty.as_str()) {
                self.error(
                    &format!("{ptr}/children"),
                    format!("`{ty}` has no children"),
                    Some(format!("children only on {}", CONTAINERS.join(", "))),
                );
            } else if let Some(arr) = c.as_array() {
                for (i, child) in arr.iter().enumerate() {
                    if let Some(n) = self.node(&format!("{ptr}/children/{i}"), child, ctx, ids) {
                        children.push(n);
                    }
                }
            } else {
                self.error(
                    &format!("{ptr}/children"),
                    "children must be an array",
                    Some("an array of nodes".into()),
                );
            }
        }
        let p = ptr;
        let kind = match ty.as_str() {
            "row" | "column" | "scroll" => {
                let c: ContainerProps = self.props(p, &ty, &props)?;
                if let Some(r) = &c.resizable {
                    self.resizable(p, &ty, c.width, r, ctx);
                }
                match ty.as_str() {
                    "row" => NodeKind::Row(c),
                    "column" => NodeKind::Column(c),
                    _ => NodeKind::Scroll(c),
                }
            }
            "sheet" => {
                let t: SheetProps = self.props(p, &ty, &props)?;
                if ctx == Ctx::Template {
                    self.error(p, "sheet cannot be used inside a template", None);
                }
                match &t.dismiss {
                    Some(a) if !self.action(&format!("{p}/dismiss"), a, ctx) => {
                        NodeKind::Unsupported {
                            type_name: ty.clone(),
                            reason: format!("unknown action `{}`", a.name()),
                        }
                    }
                    _ => NodeKind::Sheet(t),
                }
            }
            "text" => {
                let t: TextProps = self.props(p, &ty, &props)?;
                self.template_string(&format!("{p}/text"), &t.text, ctx);
                NodeKind::Text(t)
            }
            "icon" => NodeKind::Icon(self.props(p, &ty, &props)?),
            "menu_button" => {
                let t: MenuButtonProps = self.props(p, &ty, &props)?;
                if let Some(a) = &t.active {
                    self.condition(&format!("{p}/active"), a, ctx);
                }
                if let Some(s) = &t.tooltip {
                    self.note_template(s);
                }
                let mut ok = true;
                for (i, e) in t.items.iter().enumerate() {
                    let ep = format!("{p}/items/{i}");
                    let kinds = [e.label.is_some(), e.header.is_some(), e.separator]
                        .iter()
                        .filter(|x| **x)
                        .count();
                    if kinds != 1 {
                        self.error(
                            &ep,
                            "a menu entry is one of: `label` (an item), `header` or `separator`",
                            None,
                        );
                    }
                    if let Some(f) = &e.for_each {
                        self.path(&format!("{ep}/for_each"), f, ctx, false);
                    }
                    let ectx = if e.for_each.is_some() {
                        Ctx::Template
                    } else {
                        ctx
                    };
                    for (k, s) in [("label", &e.label), ("header", &e.header)] {
                        if let Some(s) = s {
                            self.template_string(&format!("{ep}/{k}"), s, ectx);
                        }
                    }
                    if let Some(c) = &e.checked {
                        self.condition(&format!("{ep}/checked"), c, ectx);
                    }
                    if let Some(a) = &e.action {
                        ok &= self.action(&format!("{ep}/action"), a, ectx);
                    }
                }
                if ok {
                    NodeKind::MenuButton(t)
                } else {
                    NodeKind::Unsupported {
                        type_name: ty.clone(),
                        reason: "unknown action in a menu entry".into(),
                    }
                }
            }
            "markdown" => {
                let t: MarkdownProps = self.props(p, &ty, &props)?;
                self.template_string(&format!("{p}/text"), &t.text, ctx);
                NodeKind::Markdown(t)
            }
            "virtual_list" => {
                let t: VirtualListProps = self.props(p, &ty, &props)?;
                if ctx == Ctx::Template {
                    self.error(p, "virtual_list cannot be used inside a template", None);
                }
                self.path(&format!("{p}/items"), &t.items, ctx, false);
                NodeKind::VirtualList(t)
            }
            "raw_json" => {
                let t: RawJsonProps = self.props(p, &ty, &props)?;
                self.path(&format!("{p}/value"), &t.value, ctx, true);
                NodeKind::RawJson(t)
            }
            "images" => {
                let t: ImagesProps = self.props(p, &ty, &props)?;
                let ptr = format!("{p}/value");
                match Path::parse(&t.value) {
                    Ok(path) => {
                        // Checked like any path; what it reads is noted
                        // as an `images` node's.
                        let uses = self.uses;
                        self.check_path(&ptr, &path, ctx, true);
                        self.uses = uses;
                        self.uses.note_images(&path);
                    }
                    Err(_) => self.path(&ptr, &t.value, ctx, true),
                }
                NodeKind::Images(t)
            }
            "collapsible" => {
                let t: CollapsibleProps = self.props(p, &ty, &props)?;
                if let Some(o) = &t.open {
                    self.condition(&format!("{p}/open"), o, ctx);
                }
                if !obj
                    .get("children")
                    .is_some_and(|c| c.as_array().is_some_and(|a| !a.is_empty()))
                {
                    self.error(
                        p,
                        "collapsible needs children: the header first, then the body",
                        Some("\"children\": [<header>, <body>...]".into()),
                    );
                }
                NodeKind::Collapsible(t)
            }
            "textarea" => {
                let t: TextareaProps = self.props(p, &ty, &props)?;
                if let Some(ph) = &t.placeholder {
                    self.static_text(&format!("{p}/placeholder"), ph);
                }
                if let Some(d) = &t.disabled {
                    self.condition(&format!("{p}/disabled"), d, ctx);
                }
                if let Some(v) = &t.value {
                    self.template_string(&format!("{p}/value"), v, ctx);
                }
                let unknown = [("submit", &t.submit), ("change", &t.change)]
                    .into_iter()
                    .filter_map(|(k, a)| Some((k, a.as_ref()?)))
                    .filter(|(k, a)| !self.action(&format!("{p}/{k}"), a, ctx))
                    .map(|(_, a)| a.name().to_owned())
                    .collect::<Vec<_>>();
                match unknown.first() {
                    Some(name) => NodeKind::Unsupported {
                        type_name: ty.clone(),
                        reason: format!("unknown action `{name}`"),
                    },
                    None => NodeKind::Textarea(t),
                }
            }
            "select" => {
                let t: SelectProps = self.props(p, &ty, &props)?;
                if ctx == Ctx::Template {
                    self.error(p, "select cannot be used inside a template", None);
                }
                if let Some(ph) = &t.placeholder {
                    self.static_text(&format!("{p}/placeholder"), ph);
                }
                self.path(&format!("{p}/options"), &t.options, ctx, true);
                if let Some(d) = &t.default {
                    self.template_string(&format!("{p}/default"), d, ctx);
                }
                match &t.change {
                    Some(a) if !self.action(&format!("{p}/change"), a, ctx) => {
                        NodeKind::Unsupported {
                            type_name: ty.clone(),
                            reason: format!("unknown action `{}`", a.name()),
                        }
                    }
                    _ => NodeKind::Select(t),
                }
            }
            "pressable" => {
                let t: PressableProps = self.props(p, &ty, &props)?;
                for (k, c) in [("selected", &t.selected), ("dimmed", &t.dimmed)] {
                    if let Some(c) = c {
                        self.condition(&format!("{p}/{k}"), c, ctx);
                    }
                }
                if self.action(&format!("{p}/action"), &t.action, ctx) {
                    NodeKind::Pressable(t)
                } else {
                    NodeKind::Unsupported {
                        type_name: ty.clone(),
                        reason: format!("unknown action `{}`", t.action.name()),
                    }
                }
            }
            "button" => {
                let t: ButtonProps = self.props(p, &ty, &props)?;
                if t.label.is_none() && t.icon.is_none() {
                    self.error(p, "a button needs a `label` or an `icon`", None);
                }
                for (k, s) in [("label", &t.label), ("tooltip", &t.tooltip)] {
                    if let Some(s) = s {
                        self.template_string(&format!("{p}/{k}"), s, ctx);
                    }
                }
                if let Some(d) = &t.disabled {
                    self.condition(&format!("{p}/disabled"), d, ctx);
                }
                if self.action(&format!("{p}/action"), &t.action, ctx) {
                    NodeKind::Button(t)
                } else {
                    NodeKind::Unsupported {
                        type_name: ty.clone(),
                        reason: format!("unknown action `{}`", t.action.name()),
                    }
                }
            }
            other => {
                self.warning(
                    &format!("{p}/type"),
                    format!("unknown primitive `{other}`; it renders as unsupported"),
                    Some(PRIMITIVES.join(", ")),
                );
                NodeKind::Unsupported {
                    type_name: other.to_owned(),
                    reason: "unknown primitive".into(),
                }
            }
        };
        Some(Node {
            id: id?,
            pointer: ptr.to_owned(),
            visible,
            kind,
            children,
        })
    }
}

/// Property names of a props type, from its schema.
pub fn prop_names<T: JsonSchema>() -> Vec<String> {
    let schema = serde_json::to_value(schema_for!(T)).unwrap_or(Value::Null);
    schema
        .get("properties")
        .and_then(Value::as_object)
        .map(|o| o.keys().cloned().collect())
        .unwrap_or_default()
}

/// Validates a definition file's text.
pub fn check(text: &str) -> Checked {
    let mut c = Checker {
        issues: Vec::new(),
        uses: DataUses::NONE,
    };
    let root: Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(e) => {
            c.error(
                "",
                format!(
                    "invalid JSON at line {} column {}: {e}",
                    e.line(),
                    e.column()
                ),
                Some("a JSON object".into()),
            );
            return Checked {
                definition: None,
                issues: c.issues,
            };
        }
    };
    let Some(obj) = root.as_object() else {
        c.error(
            "",
            "the definition must be a JSON object",
            Some("{\"version\": 1, \"layout\": ..., \"templates\": [...]}".into()),
        );
        return Checked {
            definition: None,
            issues: c.issues,
        };
    };
    for k in obj.keys() {
        if !["$schema", "version", "layout", "templates"].contains(&k.as_str()) {
            c.error(
                &format!("/{}", escape(k)),
                format!("unknown top-level key `{k}`"),
                Some("$schema, version, layout, templates".into()),
            );
        }
    }
    match obj.get("version") {
        Some(v) if v == 1 => {}
        Some(_) => c.error("/version", "unsupported version", Some("1".into())),
        None => c.error("", "missing `version`", Some("\"version\": 1".into())),
    }
    let layout = match obj.get("layout") {
        Some(v) => c.node("/layout", v, Ctx::Layout, &mut HashSet::new()),
        None => {
            c.error("", "missing `layout`", Some("a root node".into()));
            None
        }
    };
    let mut templates = Vec::new();
    match obj.get("templates") {
        None => {}
        Some(Value::Array(arr)) => {
            for (i, t) in arr.iter().enumerate() {
                let p = format!("/templates/{i}");
                let Some(o) = t.as_object() else {
                    c.error(
                        &p,
                        "a template must be an object",
                        Some("{\"name\", \"match\", \"layout\"}".into()),
                    );
                    continue;
                };
                for k in o.keys() {
                    if !["name", "match", "layout"].contains(&k.as_str()) {
                        c.error(
                            &format!("{p}/{}", escape(k)),
                            format!("unknown template key `{k}`"),
                            Some("name, match, layout".into()),
                        );
                    }
                }
                let name = o
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                if name.is_empty() {
                    c.error(
                        &format!("{p}/name"),
                        "template needs a non-empty `name`",
                        None,
                    );
                }
                let matcher = match o.get("match") {
                    Some(m) => match serde_json::from_value::<TemplateMatch>(m.clone()) {
                        Ok(m) => {
                            if let Some(w) = &m.when {
                                c.condition(&format!("{p}/match/when"), w, Ctx::Template);
                            }
                            Some(m)
                        }
                        Err(e) => {
                            c.error(
                                &format!("{p}/match"),
                                format!("invalid match: {e}"),
                                Some(format!("{{{}}}", prop_names::<TemplateMatch>().join(", "))),
                            );
                            None
                        }
                    },
                    None => {
                        c.error(&p, "template needs `match`", Some("{\"kind\": ...}".into()));
                        None
                    }
                };
                let layout = match o.get("layout") {
                    Some(v) => c.node(
                        &format!("{p}/layout"),
                        v,
                        Ctx::Template,
                        &mut HashSet::new(),
                    ),
                    None => {
                        c.error(&p, "template needs `layout`", Some("a node".into()));
                        None
                    }
                };
                if let (Some(matcher), Some(layout)) = (matcher, layout) {
                    templates.push(Template {
                        name,
                        matcher,
                        layout,
                    });
                }
            }
        }
        Some(_) => c.error(
            "/templates",
            "templates must be an array",
            Some("an array of templates".into()),
        ),
    }
    if let Some(l) = &layout {
        let mut inputs = Inputs::default();
        collect_inputs(l, &mut inputs);
        check_inputs(&mut c, l, &inputs);
        for t in &templates {
            check_inputs(&mut c, &t.layout, &inputs);
        }
    }
    let has_errors = c.issues.iter().any(|i| i.severity == Severity::Error);
    c.uses.untemplated(&templates);
    let uses = c.uses;
    Checked {
        definition: match (has_errors, layout) {
            (false, Some(layout)) => Some(Definition {
                layout,
                templates,
                uses,
            }),
            _ => None,
        },
        issues: c.issues,
    }
}

/// Ids of the main layout's input nodes (their values are `$.input.<id>`).
#[derive(Default)]
struct Inputs {
    textareas: Vec<String>,
    selects: Vec<String>,
}

impl Inputs {
    fn all(&self) -> Vec<String> {
        self.textareas
            .iter()
            .chain(&self.selects)
            .cloned()
            .collect()
    }
}

fn collect_inputs(n: &Node, out: &mut Inputs) {
    match n.kind {
        NodeKind::Textarea(_) => out.textareas.push(n.id.clone()),
        NodeKind::Select(_) => out.selects.push(n.id.clone()),
        _ => {}
    }
    for c in &n.children {
        collect_inputs(c, out);
    }
}

/// `$.input.<id>` keys an interpolated string refers to.
fn input_refs(template: &str) -> Vec<String> {
    let Ok(pieces) = path::parse_template(template) else {
        return Vec::new();
    };
    pieces
        .into_iter()
        .filter_map(|p| match p {
            path::Piece::Path(p) if p.root == Root::Data && p.first_key() == Some("input") => {
                match p.segments.get(1) {
                    Some(path::Segment::Key(k)) => Some(k.clone()),
                    _ => None,
                }
            }
            _ => None,
        })
        .collect()
}

fn check_action_inputs(c: &mut Checker, ptr: &str, a: &ActionSpec, inputs: &Inputs) {
    if let Some(input) = a.input()
        && !inputs.textareas.iter().any(|t| t == input)
    {
        c.error(
            &format!("{ptr}/input"),
            format!("no textarea with id `{input}`"),
            Some(format!("one of: {}", inputs.textareas.join(", "))),
        );
    }
    let Some(call) = a.call() else { return };
    for (arg, value) in [
        ("host", &call.host),
        ("session", &call.session),
        ("cwd", &call.cwd),
        ("value", &call.value),
    ] {
        for key in value.as_deref().map(input_refs).unwrap_or_default() {
            if !inputs.all().contains(&key) {
                c.error(
                    &format!("{ptr}/{arg}"),
                    format!("no textarea or select with id `{key}`"),
                    Some(format!("one of: {}", inputs.all().join(", "))),
                );
            }
        }
    }
}

fn check_inputs(c: &mut Checker, n: &Node, inputs: &Inputs) {
    let ptr = &n.pointer;
    match &n.kind {
        NodeKind::Button(b) => check_action_inputs(c, &format!("{ptr}/action"), &b.action, inputs),
        NodeKind::Pressable(b) => {
            check_action_inputs(c, &format!("{ptr}/action"), &b.action, inputs)
        }
        NodeKind::Textarea(t) => {
            if let Some(a) = &t.submit {
                check_action_inputs(c, &format!("{ptr}/submit"), a, inputs);
            }
            if let Some(a) = &t.change {
                check_action_inputs(c, &format!("{ptr}/change"), a, inputs);
            }
        }
        NodeKind::Select(s) => {
            if let Some(a) = &s.change {
                check_action_inputs(c, &format!("{ptr}/change"), a, inputs);
            }
        }
        _ => {}
    }
    for ch in &n.children {
        check_inputs(c, ch, inputs);
    }
}

/// The first template matching `item`, if any.
pub fn select_template<'a>(
    templates: &'a [Template],
    item: &Value,
    data: &Value,
) -> Option<&'a Template> {
    let kind = item.get("kind").and_then(Value::as_str).unwrap_or("");
    templates.iter().find(|t| {
        let m = &t.matcher;
        (m.kind == "*" || m.kind == kind)
            && m.record_type.as_ref().is_none_or(|ty| {
                let actual = item
                    .get("type")
                    .or_else(|| item.get("role"))
                    .or_else(|| item.get("tool_name"))
                    .and_then(Value::as_str);
                actual == Some(ty.as_str())
            })
            && m.when
                .as_ref()
                .is_none_or(|w| path::condition(w, Scope::new(data).with_item(item)))
    })
}

// ---------------------------------------------------------------------------
// JSON Schema

#[allow(dead_code)]
#[derive(JsonSchema)]
struct Common {
    /// Stable id, unique within the layout or template. Keeps focus, input
    /// text and scroll position across reloads.
    id: String,
    /// Render only while this condition (`path` or `!path`) holds.
    #[serde(default)]
    visible: Option<String>,
}

/// A layout node. `type` selects the primitive.
#[allow(dead_code)]
#[derive(JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
enum NodeSchema {
    /// Horizontal flex container.
    Row {
        #[serde(flatten)]
        common: Common,
        #[serde(flatten)]
        props: ContainerProps,
        #[serde(default)]
        children: Vec<NodeSchema>,
    },
    /// Vertical flex container.
    Column {
        #[serde(flatten)]
        common: Common,
        #[serde(flatten)]
        props: ContainerProps,
        #[serde(default)]
        children: Vec<NodeSchema>,
    },
    /// Vertical container that scrolls its overflow.
    Scroll {
        #[serde(flatten)]
        common: Common,
        #[serde(flatten)]
        props: ContainerProps,
        #[serde(default)]
        children: Vec<NodeSchema>,
    },
    /// Modal sheet over the window, shown while `visible` holds (only in
    /// `layout`).
    Sheet {
        #[serde(flatten)]
        common: Common,
        #[serde(flatten)]
        props: SheetProps,
        #[serde(default)]
        children: Vec<NodeSchema>,
    },
    /// Text in a design-system role.
    Text {
        #[serde(flatten)]
        common: Common,
        #[serde(flatten)]
        props: TextProps,
    },
    /// A symbol.
    Icon {
        #[serde(flatten)]
        common: Common,
        #[serde(flatten)]
        props: IconProps,
    },
    /// A borderless button opening a menu.
    MenuButton {
        #[serde(flatten)]
        common: Common,
        #[serde(flatten)]
        props: MenuButtonProps,
    },
    /// Rendered Markdown.
    Markdown {
        #[serde(flatten)]
        common: Common,
        #[serde(flatten)]
        props: MarkdownProps,
    },
    /// Long list of items rendered with templates (only in `layout`).
    VirtualList {
        #[serde(flatten)]
        common: Common,
        #[serde(flatten)]
        props: VirtualListProps,
    },
    /// Multi-line text input. Its text is `$.input.<id>`.
    Textarea {
        #[serde(flatten)]
        common: Common,
        #[serde(flatten)]
        props: TextareaProps,
    },
    Button {
        #[serde(flatten)]
        common: Common,
        #[serde(flatten)]
        props: ButtonProps,
    },
    /// Pretty-printed JSON of a bound value.
    RawJson {
        #[serde(flatten)]
        common: Common,
        #[serde(flatten)]
        props: RawJsonProps,
    },
    /// The images among a bound array of pi content blocks (base64 `data`
    /// with `mimeType`), scaled down to the available width and
    /// `max_height`.
    Images {
        #[serde(flatten)]
        common: Common,
        #[serde(flatten)]
        props: ImagesProps,
    },
    /// Drop-down choice (only in `layout`). Its value is `$.input.<id>`.
    Select {
        #[serde(flatten)]
        common: Common,
        #[serde(flatten)]
        props: SelectProps,
    },
    /// Clickable container, e.g. a session row in a template.
    Pressable {
        #[serde(flatten)]
        common: Common,
        #[serde(flatten)]
        props: PressableProps,
        #[serde(default)]
        children: Vec<NodeSchema>,
    },
    /// Expandable block: the first child is the header (click toggles), the
    /// others are the body.
    Collapsible {
        #[serde(flatten)]
        common: Common,
        #[serde(flatten)]
        props: CollapsibleProps,
        children: Vec<NodeSchema>,
    },
}

#[allow(dead_code)]
#[derive(JsonSchema)]
#[serde(deny_unknown_fields)]
struct TemplateSchema {
    /// Name for diagnostics.
    name: String,
    /// Which items use this template. The first match wins.
    #[serde(rename = "match")]
    matcher: TemplateMatch,
    /// Rendered once per matching item; `item` is bound to it.
    layout: NodeSchema,
}

/// A nursery UI definition file (`~/.config/nursery/ui.json`).
#[allow(dead_code)]
#[derive(JsonSchema)]
#[serde(deny_unknown_fields)]
struct DefinitionSchema {
    #[serde(default, rename = "$schema")]
    schema: Option<String>,
    /// Must be 1.
    version: u32,
    /// The window layout.
    layout: NodeSchema,
    /// Transcript item templates, tried in order.
    #[serde(default)]
    templates: Vec<TemplateSchema>,
}

/// The data bindings evaluate against (`$`).
#[allow(dead_code)]
#[derive(JsonSchema)]
pub struct DataModel {
    /// The open session.
    session: SessionData,
    /// The open session's transcript.
    current: CurrentData,
    /// Text of each textarea and the value of each select, by node id.
    input: std::collections::BTreeMap<String, String>,
    /// The sidebar: per host (`local`, then `babysit hosts`, then other
    /// hosts seen; only the filter's hosts when it names some) a `host`
    /// item, then that host's sessions that pass `$.filter`, newest first
    /// (none while the host's section is closed). Kept current from each
    /// host's `babysit events` (or `babysit list` every 5 s where a host
    /// has no events); a host's last rows are kept while it is unreachable.
    sessions: Vec<SessionRowData>,
    /// The session list filter (persisted in `~/.config/nursery/state.json`).
    filter: FilterData,
    /// The open process session's Log view.
    log: LogData,
    /// The open process session's Screen view.
    screen: ScreenData,
    /// Hosts a session can be started on: `local`, then `babysit hosts`
    /// (read again every minute).
    hosts: Vec<String>,
    /// Session list and action status.
    deck: DeckData,
    /// Definition load status.
    ui: UiData,
}

#[allow(dead_code)]
#[derive(JsonSchema)]
struct SessionData {
    /// A session is open.
    open: bool,
    /// The host as the sidebar names it (`This Mac`, node name, ...).
    host_label: String,
    /// `pi`, `pi (read-only)` or `process (read-only)`.
    kind_label: String,
    /// The transcript view is shown and its history has loaded.
    show_transcript: bool,
    /// A read-only session's history is still being read.
    loading: bool,
    /// Stop applies (running, no confirmation pending).
    can_stop: bool,
    /// The open session has not exited (connecting, live or reconnecting).
    running: bool,
    /// Synced and attached to a deck session that runs: commands can be
    /// sent (status `live`).
    connected: bool,
    /// Status flags, one per status, for conditions.
    connecting: bool,
    reconnecting: bool,
    exited: bool,
    /// Connected and pi is streaming (Abort makes sense).
    can_abort: bool,
    /// The output stream is attached (any kind; `connected` also needs
    /// `writable`).
    live: bool,
    /// deck, pi_rpc or process (empty when none is open).
    kind: String,
    /// nursery controls this kind of session (deck): prompts, abort,
    /// dialogs, while `connected`. A deck session that no longer runs is
    /// replayed from its output and never `connected`.
    writable: bool,
    /// nursery only reads this session (kinds pi_rpc and process).
    read_only: bool,
    /// transcript (deck, pi_rpc), log or screen (process).
    view: String,
    /// One flag per view.
    view_transcript: bool,
    view_log: bool,
    view_screen: bool,
    /// The open session is a process (Log and Screen views).
    is_process: bool,
    /// Stop was clicked once for this read-only session; the next Stop
    /// kills it.
    stop_pending: bool,
    /// `Stop`, or `Confirm Stop` while `stop_pending`.
    stop_label: String,
    /// `local`, an SSH destination, or `ts://<name>` (empty when none is open).
    host: String,
    /// babysit session id (empty when none is open).
    id: String,
    /// The open session's title from its list row, null without one.
    title: Option<String>,
    /// The title, else the id (empty when none is open).
    label: String,
    /// Byte offset read so far.
    offset: u64,
    /// none, connecting, live, reconnecting, exited, error.
    status: String,
    /// Human-readable status, e.g. `reconnecting from offset 1234` or
    /// `exited (killed, exit code 143)`.
    status_text: String,
    /// reconnecting: the offset it resumes from.
    reconnect_offset: Option<u64>,
    /// exited: babysit state and exit code.
    exit_state: Option<String>,
    exit_code: Option<i64>,
    /// error: what failed (status or attach).
    error: Option<String>,
}

/// A row of `$.sessions`: template kind `session` (fields below) or `host`
/// (`key` = `host:<host>`, `host`, `label` such as `This Mac`, `local`,
/// `collapsed`, `count`, `empty`).
#[allow(dead_code)]
#[derive(JsonSchema)]
struct SessionRowData {
    /// `host/id`.
    key: String,
    /// Always `session`.
    kind: String,
    /// deck (namespace pi-rpc), pi_rpc (another `pi --mode rpc`, e.g. a
    /// pi-babysit subagent) or process (anything else).
    session_kind: String,
    /// One flag per kind.
    deck: bool,
    pi_rpc: bool,
    process: bool,
    /// nursery only reads this session (not deck).
    read_only: bool,
    host: String,
    id: String,
    /// Human-readable title (babysit 0.22.0 `run --title` / `babysit
    /// title`), null without one.
    title: Option<String>,
    /// The title, else the id.
    label: String,
    namespace: Option<String>,
    /// The command line on one line (an exec wrapper is left out).
    command: String,
    /// Working directory, when babysit reports one (0.20.0 does not).
    cwd: Option<String>,
    /// babysit state: running, exited, killed, ...
    state: String,
    running: bool,
    /// Ended on its own with a non-zero exit code (not killed).
    failed: bool,
    /// Stop applies (running, no confirmation pending).
    can_stop: bool,
    /// Stop was clicked once for this read-only session; the next Stop
    /// kills it.
    stop_pending: bool,
    exit_code: Option<i64>,
    /// RFC 3339 start time.
    started_at: Option<String>,
    /// Start time as `YYYY-MM-DD HH:MM` (UTC).
    started: Option<String>,
    /// This is the open session.
    selected: bool,
    /// The babysit list row as is. Only when the definition reads it (see
    /// ui-definition.md).
    raw: Value,
}

#[allow(dead_code)]
#[derive(JsonSchema)]
struct DeckData {
    /// Hosts whose session list is unreachable, with why (their last rows
    /// are kept).
    list_error: Option<String>,
    /// `babysit hosts` failed (the last hosts are kept; at first only
    /// `local`).
    hosts_error: Option<String>,
    /// Every known host (`local` and `babysit hosts`) has reported its list
    /// or an error at least once.
    list_loaded: bool,
    /// A started action is in progress (e.g. starting a session).
    busy: Option<String>,
    /// Result of the last session action.
    notice: Option<NoticeData>,
    /// A Stop waiting for its confirming click: `{host, id, kind}`.
    confirm_stop: Option<Value>,
    /// The new-session sheet is open: `{host, label}`.
    new_session: Option<Value>,
}

#[allow(dead_code)]
#[derive(JsonSchema)]
struct FilterData {
    /// Whitespace-separated terms matched against id, command and namespace.
    query: String,
    /// Hosts shown (empty: every host).
    hosts: Vec<String>,
    /// Kinds shown: deck, pi_rpc, process.
    kinds: Vec<String>,
    /// Only running sessions.
    running_only: bool,
    /// Namespace prefix (empty: any).
    namespace: String,
    /// One flag per kind in `kinds`.
    kind_deck: bool,
    kind_pi_rpc: bool,
    kind_process: bool,
    /// No host restriction (`hosts` is empty).
    all_hosts: bool,
    /// One entry per known host: `{host, label, checked}`.
    host_items: Vec<Value>,
    /// `all`, the one host shown, or `N hosts`.
    host_choice: String,
    /// Options for a host select: `all`, `local`, then every known host.
    host_choices: Vec<String>,
    /// The filter equals the default (deck + pi_rpc, running only).
    is_default: bool,
    /// Rows shown, rows listed, rows hidden by the filter.
    shown: u64,
    total: u64,
    hidden: u64,
}

#[allow(dead_code)]
#[derive(JsonSchema)]
struct LogData {
    /// The last lines (`{key, kind: "log_line", text}`), escapes stripped.
    lines: Vec<Value>,
    count: u64,
    /// Lines dropped from the front (at most 5000 are kept).
    dropped: u64,
    truncated: bool,
}

#[allow(dead_code)]
#[derive(JsonSchema)]
struct ScreenData {
    /// A screenshot has arrived.
    loaded: bool,
    /// The screen as text (trailing blank rows removed).
    text: String,
    cols: u64,
    rows: u64,
    seq: Option<u64>,
    hash: Option<String>,
    alternate: bool,
    /// The last screenshot failed.
    error: Option<String>,
}

#[allow(dead_code)]
#[derive(JsonSchema)]
struct NoticeData {
    /// info or error.
    level: String,
    /// `level` is error.
    error: bool,
    text: String,
}

#[allow(dead_code)]
#[derive(JsonSchema)]
struct CurrentData {
    /// Transcript items. A read-only transcript that does not start at the
    /// beginning of the output has an `earlier` row first. Keys stay the
    /// same when earlier output is loaded.
    items: Vec<ItemData>,
    /// How far the items moved down in `items` since the session opened,
    /// by loading earlier output (negative when only the `earlier` row
    /// went): clients keep their scroll position with it.
    prepended: i64,
    /// A run is active (between agent_start and agent_settled).
    streaming: bool,
    /// Last `get_state` data from pi.
    state: Value,
    /// What extensions set with setStatus / setWidget / setTitle.
    extension: ExtensionData,
    /// Pending steering and follow-up messages (`queue_update`).
    queue: QueueData,
}

#[allow(dead_code)]
#[derive(JsonSchema)]
struct ExtensionData {
    /// `[{key, text}]` from setStatus.
    statuses: Vec<Value>,
    /// The status texts joined with ` · `.
    status_text: String,
    /// `[{key, lines, placement}]` from setWidget.
    widgets: Vec<Value>,
    /// Lines of the widgets placed above / below the editor.
    widgets_above_text: String,
    widgets_below_text: String,
    /// Last setTitle.
    title: Option<String>,
    /// Last info notify (pi shows it as a transient toast).
    toast: Option<String>,
    /// There is a status or an above-editor widget to show.
    visible: bool,
}

#[allow(dead_code)]
#[derive(JsonSchema)]
struct QueueData {
    steering: Vec<String>,
    follow_up: Vec<String>,
    /// One line per message (first line of each).
    steering_text: String,
    follow_up_text: String,
    /// Something is queued.
    pending: bool,
}

/// A transcript item. `kind` decides which other fields exist.
#[allow(dead_code)]
#[derive(JsonSchema)]
struct ItemData {
    /// Stable key.
    key: u64,
    /// user, assistant, message, tool, extension_ui, raw, text, notice;
    /// `earlier` marks output not loaded yet before a read-only transcript
    /// (first item; loaded when scrolled to).
    kind: String,
    /// earlier: the earlier output is being read.
    loading: Option<bool>,
    /// user/assistant/message/text/notice: the text.
    text: Option<String>,
    /// assistant: thinking text.
    thinking: Option<String>,
    /// assistant: content blocks (`{type: text|thinking|toolCall, ...}`).
    /// Only when the definition reads them (see ui-definition.md).
    blocks: Option<Vec<Value>>,
    /// assistant: still streaming.
    streaming: Option<bool>,
    /// assistant: has text, thinking or an error, or is streaming (false for
    /// a message that only holds tool calls).
    has_content: Option<bool>,
    /// assistant: created mid-stream before its message_start was seen.
    placeholder: Option<bool>,
    stop_reason: Option<String>,
    error: Option<String>,
    /// message: role (system, bashExecution, custom, ...).
    role: Option<String>,
    /// raw: record type; raw/message/extension_ui: the record (raw: the
    /// last one of a group).
    #[serde(rename = "type")]
    record_type: Option<String>,
    record: Option<Value>,
    /// raw: why it is shown raw.
    reason: Option<String>,
    /// raw: consecutive unknown records of one type are grouped: how many,
    /// whether more than one, and all of them.
    count: Option<u64>,
    grouped: Option<bool>,
    records: Option<Vec<Value>>,
    /// tool: the tool call id, tool name and arguments (`Null` while they
    /// stream; `args` only when the definition reads it, see ui-definition.md).
    tool_call_id: Option<String>,
    tool_name: Option<String>,
    args: Option<Value>,
    /// tool: arguments as pretty JSON, or the streamed argument text.
    args_text: Option<String>,
    /// tool: one-line description from the arguments (command, path, ...).
    summary: Option<String>,
    /// tool: streaming, pending, running, done, error, interrupted.
    status: Option<String>,
    /// tool: `running…`, `1.2 s`, `error · 85 ms`, `interrupted`, ...
    status_text: Option<String>,
    /// tool: not finished yet.
    running: Option<bool>,
    /// tool: finished (done, error or interrupted).
    done: Option<bool>,
    interrupted: Option<bool>,
    /// tool: finished without an error.
    succeeded: Option<bool>,
    /// tool: latest partial result and final result as sent by pi. Only
    /// when the definition reads them (see ui-definition.md).
    partial: Option<Value>,
    result: Option<Value>,
    /// tool: text of the result (or partial result), at most 200 lines.
    result_text: Option<String>,
    /// tool: first line of the result text.
    result_preview: Option<String>,
    /// tool: the result is an error; notice: `level` is error.
    is_error: Option<bool>,
    duration_ms: Option<u64>,
    /// tool: `85 ms`, `1.2 s`.
    duration: Option<String>,
    /// tool: shell, file, agent or other, with one flag per kind.
    tool_kind: Option<String>,
    kind_shell: Option<bool>,
    kind_file: Option<bool>,
    kind_agent: Option<bool>,
    kind_other: Option<bool>,
    /// tool (edit): the changes as `- old` / `+ new` lines.
    diff_text: Option<String>,
    has_diff: Option<bool>,
    /// tool: the result has image blocks (show them with an `images` node
    /// on `item.result.content`).
    has_images: Option<bool>,
    /// extension_ui: the request id the response must carry.
    request_id: Option<String>,
    /// extension_ui: select, confirm, input, editor.
    method: Option<String>,
    /// extension_ui: request fields.
    title: Option<String>,
    message: Option<String>,
    options: Option<Vec<String>>,
    /// extension_ui: the options joined with ` · `.
    options_text: Option<String>,
    /// extension_ui (input): the request's `placeholder`.
    input_placeholder: Option<String>,
    prefill: Option<String>,
    timeout_ms: Option<u64>,
    /// extension_ui: how nursery answered (`cancelled`, ...), null while
    /// pending.
    response: Option<String>,
    pending: Option<bool>,
    /// notice: info, warning, error.
    level: Option<String>,
    /// notice: `level` is warning / info.
    is_warning: Option<bool>,
    is_info: Option<bool>,
}

#[allow(dead_code)]
#[derive(JsonSchema)]
struct UiData {
    /// `ok` or `error`.
    status: String,
    /// Errors of the last failed load.
    errors: Vec<Value>,
}

/// The JSON Schema for definition files, with the data model under
/// `x-data-model` and the known actions under `x-actions`.
pub fn json_schema() -> Value {
    let mut s = serde_json::to_value(schema_for!(DefinitionSchema)).expect("schema");
    s["x-data-model"] = serde_json::to_value(schema_for!(DataModel)).expect("schema");
    s["x-actions"] = json!({
        "send_prompt": "Send the input textarea's text as `prompt` (with streamingBehavior `steer` while streaming); clears it.",
        "abort": "Send `abort`.",
        "open_session": "Open a session: `session` (and `host`), or the template item's `host`/`id`. Closes the previously open session's connection (the session keeps running). Deck sessions get full control; pi_rpc sessions a read-only transcript; processes read-only Log and Screen views.",
        "new_session": "Start `pi --mode rpc` under babysit on `host` (namespace pi-rpc, optional `cwd`), then open it. Closes the new-session sheet.",
        "begin_new_session": "Open the new-session sheet for `host` (default: the open session's host, else local); `$.deck.new_session` is set while it is open.",
        "cancel_new_session": "Close the new-session sheet.",
        "toggle_host": "Open or close the sidebar section of host `value` (default: the template item's `host`). Persisted.",
        "stop_session": "Kill a session (`session`/`host`, the template item, or the open one) with babysit kill. Sessions that are not deck sessions need a second, confirming Stop.",
        "send_rpc": "Send `rpc` (interpolated) as a pi RPC command. Never sent to read-only sessions.",
        "set_filter": "Set filter `field` (query, hosts, kinds, running_only, namespace) to `value`; lists are comma-separated, hosts `all` means every host. Persisted.",
        "toggle_filter": "Flip `running_only`, or add/remove `value` in `kinds` or `hosts`. Persisted.",
        "reset_filter": "Restore the default filter (deck + pi_rpc, running only).",
        "set_view": "Switch the open session's view to `value`: transcript, log or screen (log and screen are for process sessions).",
    });
    s["x-path-language"] = json!(
        "`$` (data model) or `item` (template item), then `.key` / `[index]` segments. Conditions: `path` or `!path`. Strings interpolate `{{ path }}`."
    );
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_definition_is_valid() {
        let c = check(DEFAULT_DEFINITION);
        assert!(c.issues.is_empty(), "{:#?}", c.issues);
        assert!(c.ok());
    }

    /// The optional fields a definition reads; definitions that read them
    /// are valid and get them.
    #[test]
    fn definitions_name_the_optional_fields_they_read() {
        let uses = |text: &str| check(text).definition.expect("valid").uses;
        // The default reads tool results only for their images.
        assert_eq!(
            uses(DEFAULT_DEFINITION),
            DataUses {
                result_images: true,
                ..DataUses::NONE
            }
        );
        let def = |tool: &str, menu: &str| {
            format!(
                r#"{{"version": 1, "layout": {{"id": "root", "type": "column", "children": [
                    {{"id": "l", "type": "virtual_list", "items": "$.current.items"}},
                    {{"id": "m", "type": "menu_button", "icon": "filter", "tooltip": "{menu}", "items": [{{"label": "x"}}]}}
                ]}}, "templates": [
                    {{"name": "t", "match": {{"kind": "tool"}}, "layout": {{"id": "t", "type": "text", "text": "{tool}"}}}},
                    {{"name": "a", "match": {{"kind": "assistant"}}, "layout": {{"id": "a", "type": "text", "text": "{{{{ item.text }}}}"}}}},
                    {{"name": "s", "match": {{"kind": "session"}}, "layout": {{"id": "s", "type": "text", "text": "{{{{ item.id }}}}"}}}}
                ]}}"#
            )
        };
        assert_eq!(uses(&def("{{ item.summary }}", "")), DataUses::NONE);
        assert_eq!(
            uses(&def("{{ item.result.content }}", "")),
            DataUses {
                result: true,
                result_images: true,
                ..DataUses::NONE
            }
        );
        // Menu tooltips are interpolated too.
        assert_eq!(
            uses(&def("", "{{ $.sessions[0].raw.cmd }}")),
            DataUses {
                session_raw: true,
                ..DataUses::NONE
            }
        );
        // Items without a template are shown whole.
        let untemplated = r#"{"version": 1, "layout": {"id": "l", "type": "virtual_list", "items": "$.current.items"}}"#;
        assert_eq!(uses(untemplated), DataUses::ALL);
    }

    fn pointers(text: &str) -> Vec<(Severity, String)> {
        check(text)
            .issues
            .into_iter()
            .map(|i| (i.severity, i.pointer))
            .collect()
    }

    #[test]
    fn errors_have_pointers() {
        let text = r#"{"version": 1, "layout": {"id": "root", "type": "column", "children": [
            {"id": "a", "type": "text", "text": "{{ $.nope }}"},
            {"id": "a", "type": "text", "txt": "x"},
            {"type": "icon", "symbol": "plus"},
            {"id": "b", "type": "button", "label": "go", "action": {"name": "send_prompt", "input": "missing"}},
            {"id": "c", "type": "text", "text": "{{ item.text }}"},
            {"id": "d", "type": "text", "text": "{{ $.current"}
        ]}}"#;
        let c = check(text);
        assert!(!c.ok());
        let p = pointers(text);
        let e = |s: &str| (Severity::Error, s.to_owned());
        assert!(p.contains(&e("/layout/children/0/text")), "{p:?}");
        assert!(p.contains(&e("/layout/children/1/id")), "{p:?}");
        assert!(p.contains(&e("/layout/children/1/txt")), "{p:?}");
        assert!(p.contains(&e("/layout/children/2")), "{p:?}");
        assert!(p.contains(&e("/layout/children/3/action/input")), "{p:?}");
        assert!(p.contains(&e("/layout/children/4/text")), "{p:?}");
        assert!(p.contains(&e("/layout/children/5/text")), "{p:?}");
        assert!(
            c.issues.iter().all(|i| i.expected.is_some()),
            "{:#?}",
            c.issues
        );
    }

    #[test]
    fn resizable_needs_a_width_within_its_limits() {
        let def = |nodes: &str| {
            format!(
                r#"{{"version": 1, "layout": {{"id": "root", "type": "row", "children": [{nodes}]}},
                "templates": [{{"name": "t", "match": {{"kind": "user"}}, "layout":
                    {{"id": "t", "type": "column", "width": 100, "resizable": {{"min": 50, "max": 200}}}}}}]}}"#
            )
        };
        let ok = def(
            r#"{"id": "a", "type": "column", "width": 260, "resizable": {"min": 200, "max": 480}},
            {"id": "b", "type": "row", "width": 200, "resizable": {"min": 200, "max": 200}}"#,
        );
        let p = pointers(&ok);
        let e = |s: &str| (Severity::Error, s.to_owned());
        // Only the template's container is wrong.
        assert_eq!(p, vec![e("/templates/0/layout/resizable")]);

        let bad = def(
            r#"{"id": "a", "type": "column", "resizable": {"min": 200, "max": 480}},
            {"id": "b", "type": "column", "width": 100, "resizable": {"min": 200, "max": 480}},
            {"id": "c", "type": "column", "width": 300, "resizable": {"min": 400, "max": 200}},
            {"id": "d", "type": "scroll", "width": 300, "resizable": {"min": 200, "max": 400}},
            {"id": "f", "type": "column", "width": 300, "resizable": {"min": 200}},
            {"id": "g", "type": "column", "width": 300, "resizable": {"min": 0, "max": 400}}"#,
        );
        let c = check(&bad);
        assert!(!c.ok());
        let p = pointers(&bad);
        for ptr in [
            "/layout/children/0/resizable",
            "/layout/children/1/width",
            "/layout/children/2/resizable",
            "/layout/children/3/resizable",
            "/layout/children/4",
            "/layout/children/5/resizable",
        ] {
            assert!(p.contains(&e(ptr)), "{ptr}: {p:?}");
        }
        assert!(
            c.issues.iter().all(|i| i.expected.is_some()),
            "{:#?}",
            c.issues
        );
    }

    #[test]
    fn resizable_clamps_to_its_limits() {
        let r = Resizable {
            min: 200.,
            max: 480.,
        };
        assert_eq!(r.clamp(100.), 200.);
        assert_eq!(r.clamp(300.), 300.);
        assert_eq!(r.clamp(900.), 480.);
    }

    #[test]
    fn unknown_primitive_and_action_are_warnings() {
        let text = r#"{"version": 1, "layout": {"id": "root", "type": "column", "children": [
            {"id": "x", "type": "hologram", "beam": 3},
            {"id": "y", "type": "button", "label": "fly", "action": "teleport"}
        ]}}"#;
        let c = check(text);
        assert!(c.ok(), "{:#?}", c.issues);
        let def = c.definition.unwrap();
        assert!(matches!(
            def.layout.children[0].kind,
            NodeKind::Unsupported { .. }
        ));
        assert!(matches!(
            def.layout.children[1].kind,
            NodeKind::Unsupported { .. }
        ));
        assert_eq!(c.issues.len(), 2);
        assert_eq!(c.issues[0].pointer, "/layout/children/0/type");
        assert_eq!(c.issues[1].pointer, "/layout/children/1/action");
    }

    #[test]
    fn filter_controls_and_views() {
        let ok = r#"{"version": 1, "layout": {"id": "root", "type": "column", "children": [
            {"id": "q", "type": "textarea", "value": "{{ $.filter.query }}",
             "change": {"name": "set_filter", "field": "query", "value": "{{ $.input.q }}"}},
            {"id": "h", "type": "select", "options": "$.filter.host_choices", "default": "{{ $.filter.host_choice }}",
             "change": {"name": "set_filter", "field": "hosts", "value": "{{ $.input.h }}"}},
            {"id": "k", "type": "pressable", "selected": "$.filter.kind_deck",
             "action": {"name": "toggle_filter", "field": "kinds", "value": "deck"}},
            {"id": "r", "type": "button", "label": "x", "action": {"name": "toggle_filter", "field": "running_only"}},
            {"id": "z", "type": "button", "label": "x", "action": "reset_filter"},
            {"id": "v", "type": "button", "label": "x", "action": {"name": "set_view", "value": "screen"}},
            {"id": "l", "type": "virtual_list", "items": "$.log.lines"},
            {"id": "s", "type": "text", "text": "{{ $.screen.text }}"}
        ]}}"#;
        let c = check(ok);
        assert!(c.issues.is_empty(), "{:#?}", c.issues);

        let bad = r#"{"version": 1, "layout": {"id": "root", "type": "column", "children": [
            {"id": "a", "type": "button", "label": "x", "action": {"name": "set_filter", "value": "x"}},
            {"id": "b", "type": "button", "label": "x", "action": {"name": "set_filter", "field": "color", "value": "x"}},
            {"id": "c", "type": "button", "label": "x", "action": {"name": "set_filter", "field": "query"}},
            {"id": "d", "type": "button", "label": "x", "action": {"name": "toggle_filter", "field": "kinds"}},
            {"id": "e", "type": "button", "label": "x", "action": {"name": "toggle_filter", "field": "query", "value": "x"}},
            {"id": "f", "type": "button", "label": "x", "action": {"name": "set_view", "value": "movie"}},
            {"id": "g", "type": "button", "label": "x", "action": "set_view"},
            {"id": "h", "type": "button", "label": "x", "action": {"name": "reset_filter", "field": "query"}},
            {"id": "i", "type": "textarea", "change": {"name": "set_filter", "field": "query", "value": "{{ $.input.nope }}"}},
            {"id": "j", "type": "textarea", "value": "{{ $.filter"}
        ]}}"#;
        let c = check(bad);
        assert!(!c.ok());
        let p = pointers(bad);
        let e = |s: &str| (Severity::Error, s.to_owned());
        for ptr in [
            "/layout/children/0/action",
            "/layout/children/1/action/field",
            "/layout/children/2/action",
            "/layout/children/3/action",
            "/layout/children/4/action/field",
            "/layout/children/5/action/value",
            "/layout/children/6/action",
            "/layout/children/7/action/field",
            "/layout/children/8/change/value",
            "/layout/children/9/value",
        ] {
            assert!(p.contains(&e(ptr)), "{ptr}: {p:?}");
        }
        // An unknown action in `change` makes a placeholder.
        let unknown = r#"{"version": 1, "layout": {"id": "root", "type": "column", "children": [
            {"id": "q", "type": "textarea", "change": "teleport"}
        ]}}"#;
        let c = check(unknown);
        assert!(c.ok());
        assert!(matches!(
            c.definition.unwrap().layout.children[0].kind,
            NodeKind::Unsupported { .. }
        ));
    }

    #[test]
    fn session_primitives_and_action_arguments() {
        let ok = r#"{"version": 1, "layout": {"id": "root", "type": "column", "children": [
            {"id": "host", "type": "select", "options": "$.hosts", "default": "local"},
            {"id": "cwd", "type": "textarea", "submit": {"name": "new_session", "host": "{{ $.input.host }}", "cwd": "{{ $.input.cwd }}"}},
            {"id": "stop", "type": "button", "label": "Stop", "action": "stop_session"},
            {"id": "list", "type": "virtual_list", "items": "$.sessions", "follow_tail": false}
        ]}, "templates": [
            {"name": "row", "match": {"kind": "session"}, "layout": {"id": "r", "type": "pressable",
             "action": "open_session", "selected": "item.selected", "direction": "row",
             "children": [{"id": "t", "type": "text", "text": "{{ item.id }}"}]}}
        ]}"#;
        let c = check(ok);
        assert!(c.issues.is_empty(), "{:#?}", c.issues);
        let def = c.definition.unwrap();
        assert!(matches!(def.layout.children[0].kind, NodeKind::Select(_)));
        assert!(matches!(
            def.templates[0].layout.kind,
            NodeKind::Pressable(_)
        ));
        assert_eq!(def.templates[0].layout.children.len(), 1);

        let bad = r#"{"version": 1, "layout": {"id": "root", "type": "column", "children": [
            {"id": "a", "type": "button", "label": "x", "action": "new_session"},
            {"id": "b", "type": "button", "label": "x", "action": {"name": "new_session", "host": "{{ $.input.nope }}"}},
            {"id": "c", "type": "button", "label": "x", "action": {"name": "abort", "cwd": "/"}},
            {"id": "d", "type": "button", "label": "x", "action": {"name": "open_session", "host": "local"}},
            {"id": "e", "type": "select", "options": "hosts"},
            {"id": "f", "type": "pressable", "action": "open_session", "selected": "$.nope"},
            {"id": "g", "type": "button", "label": "x", "action": {"name": "send_prompt", "input": "e"}}
        ]}, "templates": [
            {"name": "t", "match": {"kind": "*"}, "layout": {"id": "s", "type": "select", "options": "item.x"}}
        ]}"#;
        let c = check(bad);
        assert!(!c.ok());
        let p = pointers(bad);
        let e = |s: &str| (Severity::Error, s.to_owned());
        for want in [
            "/layout/children/0/action",
            "/layout/children/1/action/host",
            "/layout/children/2/action/cwd",
            "/layout/children/3/action/host",
            "/layout/children/4/options",
            "/layout/children/5/selected",
            "/layout/children/6/action/input",
            "/templates/0/layout",
        ] {
            assert!(p.contains(&e(want)), "{want} missing in {p:?}");
        }
        assert!(
            c.issues
                .iter()
                .all(|i| i.expected.is_some() || i.message.contains("inside a template")),
            "{:#?}",
            c.issues
        );
    }

    #[test]
    fn collapsible_markdown_breaks_and_disabled_textarea() {
        let ok = r#"{"version": 1, "layout": {"id": "root", "type": "column", "children": [
            {"id": "in", "type": "textarea", "disabled": "!$.session.connected"}
        ]}, "templates": [
            {"name": "t", "match": {"kind": "tool"}, "layout": {"id": "c", "type": "collapsible",
             "open": "item.running", "surface": "card", "children": [
                {"id": "h", "type": "text", "text": "{{ item.tool_name }}"},
                {"id": "b", "type": "markdown", "text": "{{ item.result_text }}", "breaks": true}
             ]}}
        ]}"#;
        let c = check(ok);
        assert!(c.issues.is_empty(), "{:#?}", c.issues);
        let def = c.definition.unwrap();
        assert!(matches!(
            def.templates[0].layout.kind,
            NodeKind::Collapsible(CollapsibleProps {
                surface: Some(Surface::Card),
                ..
            })
        ));
        assert_eq!(def.templates[0].layout.children.len(), 2);
        assert!(matches!(
            &def.templates[0].layout.children[1].kind,
            NodeKind::Markdown(MarkdownProps { breaks: true, .. })
        ));

        let bad = r#"{"version": 1, "layout": {"id": "root", "type": "column", "children": [
            {"id": "in", "type": "textarea", "disabled": "$.nope"},
            {"id": "c1", "type": "collapsible"},
            {"id": "c2", "type": "collapsible", "open": "item.x", "children": [{"id": "h", "type": "text", "text": "h"}]}
        ]}}"#;
        let p = pointers(bad);
        let e = |s: &str| (Severity::Error, s.to_owned());
        for want in [
            "/layout/children/0/disabled",
            "/layout/children/1",
            "/layout/children/2/open",
        ] {
            assert!(p.contains(&e(want)), "{want} missing in {p:?}");
        }
    }

    #[test]
    fn design_system_primitives() {
        let ok = r#"{"version": 1, "layout": {"id": "root", "type": "row", "children": [
            {"id": "bar", "type": "row", "surface": "bar", "separator": ["top"], "drag": true, "children": [
                {"id": "i", "type": "icon", "symbol": "globe", "style": "tertiary"},
                {"id": "t", "type": "text", "text": "x", "style": "headline", "truncate": true},
                {"id": "plus", "type": "button", "icon": "plus", "variant": "borderless", "hover_only": true,
                 "action": {"name": "begin_new_session", "host": "local"}},
                {"id": "m", "type": "menu_button", "icon": "filter", "upward": true, "active": "!$.filter.is_default", "items": [
                    {"header": "Hosts"},
                    {"label": "{{ item.label }}", "for_each": "$.filter.host_items", "checked": "item.checked",
                     "action": {"name": "toggle_filter", "field": "hosts", "value": "{{ item.host }}"}},
                    {"separator": true},
                    {"label": "Running Only", "checked": "$.filter.running_only", "action": {"name": "toggle_filter", "field": "running_only"}}
                ]}
            ]},
            {"id": "sheet", "type": "sheet", "visible": "$.deck.new_session", "dismiss": "cancel_new_session", "children": [
                {"id": "cwd", "type": "textarea", "submit": {"name": "new_session", "host": "{{ $.deck.new_session.host }}", "cwd": "{{ $.input.cwd }}"}}
            ]}
        ]}}"#;
        let c = check(ok);
        assert!(c.issues.is_empty(), "{:#?}", c.issues);

        let bad = r#"{"version": 1, "layout": {"id": "root", "type": "row", "children": [
            {"id": "a", "type": "text", "text": "x", "color": "red"},
            {"id": "b", "type": "button", "action": "abort"},
            {"id": "c", "type": "menu_button", "icon": "filter", "items": [{"label": "x", "separator": true}]},
            {"id": "d", "type": "icon", "symbol": "rocket"}
        ]}}"#;
        let p = pointers(bad);
        let e = |s: &str| (Severity::Error, s.to_owned());
        for want in [
            "/layout/children/0/color",
            "/layout/children/1",
            "/layout/children/2/items/0",
            "/layout/children/3",
        ] {
            assert!(p.contains(&e(want)), "{want} missing in {p:?}");
        }
    }

    #[test]
    fn invalid_json_is_reported() {
        let c = check("{ not json");
        assert!(!c.ok());
        assert_eq!(c.issues[0].pointer, "");
    }

    #[test]
    fn placeholders_are_not_interpolated() {
        let c = check(
            r#"{"version": 1, "layout": {"id": "r", "type": "column", "children": [
            {"id": "t", "type": "textarea", "placeholder": "{{ $.session.id }}"}
        ]}}"#,
        );
        assert!(!c.ok());
        assert_eq!(c.issues[0].pointer, "/layout/children/0/placeholder");
    }

    #[test]
    fn template_selection() {
        let text = r#"{"version": 1, "layout": {"id": "r", "type": "column"}, "templates": [
            {"name": "queue", "match": {"kind": "raw", "type": "queue_update"}, "layout": {"id": "q", "type": "text", "text": "queue"}},
            {"name": "babysit", "match": {"kind": "tool", "type": "babysit_run"}, "layout": {"id": "b", "type": "text", "text": "{{ item.summary }}"}},
            {"name": "tool", "match": {"kind": "tool"}, "layout": {"id": "t", "type": "text", "text": "{{ item.tool_name }}"}},
            {"name": "error", "match": {"kind": "assistant", "when": "item.error"}, "layout": {"id": "e", "type": "text", "text": "{{ item.error }}"}},
            {"name": "assistant", "match": {"kind": "assistant"}, "layout": {"id": "a", "type": "markdown", "text": "{{ item.text }}"}},
            {"name": "any", "match": {"kind": "*"}, "layout": {"id": "z", "type": "raw_json", "value": "item"}}
        ]}"#;
        let c = check(text);
        assert!(c.ok(), "{:#?}", c.issues);
        let t = c.definition.unwrap().templates;
        let data = json!({});
        let name = |item: Value| select_template(&t, &item, &data).map(|t| t.name.clone());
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
            name(json!({"kind": "tool", "tool_name": "babysit_run"})).as_deref(),
            Some("babysit")
        );
        assert_eq!(
            name(json!({"kind": "tool", "tool_name": "bash"})).as_deref(),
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
            select_template(&t[..2], &json!({"kind": "user"}), &data),
            None
        );
    }

    #[test]
    fn schema_lists_primitives_and_data_model() {
        let s = json_schema().to_string();
        for p in PRIMITIVES {
            assert!(s.contains(&format!("\"{p}\"")), "{p} missing from schema");
        }
        assert!(s.contains("x-data-model"));
        assert!(s.contains("follow_tail"));
    }
}
