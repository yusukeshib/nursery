//! The JSON Schema of definition files (`nursery schema`): the node
//! and template types below, with the data model ([`DataModel`]) under
//! `x-data-model`, the actions under `x-actions` and the path language
//! under `x-path-language`. The node types exist only for the schema; the
//! checker ([`super::check()`]) reads the props types of [`super::model`].

use schemars::{JsonSchema, schema_for};
use serde_json::{Value, json};

use super::DataModel;
use super::model::*;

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
    /// A color tag as a small colored dot (Finder's tag after a file name).
    Tag {
        #[serde(flatten)]
        common: Common,
        #[serde(flatten)]
        props: TagProps,
    },
    /// One line of runs, some of them links (`{text, url, tint, quiet}`).
    Spans {
        #[serde(flatten)]
        common: Common,
        #[serde(flatten)]
        props: SpansProps,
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
        "begin_rename": "Open the Rename sheet for a session (`session`/`host`, the template item, or the open one); `$.deck.rename` is set while it is open.",
        "cancel_rename": "Close the Rename sheet.",
        "apply_update": "Install the verified update in `$.deck.update` (replaces nursery.app) and restart nursery. Only from a click: nursery never restarts on its own.",
        "rename_session": "Set a session's title (`session`/`host`, the template item, or the open one) to `value` with babysit title; an empty `value` removes it. Closes the Rename sheet.",
        "toggle_host": "Open or close the sidebar section of host `value` (default: the template item's `host`). Persisted.",
        "set_tag": "Set a session's color tag (`session`/`host`, the template item, or the open one) to `value` (red, orange, yellow, green, blue, purple, gray), replacing another; its current color clears it. One color per session. A menu's `tag` entry sets `value` to the dot clicked. Kept by nursery in state.json.",
        "stop_session": "Kill a session (`session`/`host`, the template item, or the open one) with babysit kill. Sessions that are not deck sessions need a second, confirming Stop: the first sets `$.deck.confirm_stop` (the default definition shows a confirmation sheet).",
        "cancel_stop": "Drop a Stop waiting for its confirmation (`$.deck.confirm_stop`). Any other action drops it too.",
        "send_rpc": "Send `rpc` (interpolated) as a pi RPC command. Never sent to read-only sessions.",
        "set_filter": "Set filter `field` (query, hosts, kinds, running_only, namespace) to `value`; lists are comma-separated, hosts `all` means every host. Persisted.",
        "toggle_filter": "Flip `running_only`, or add/remove `value` in `kinds` or `hosts`. Persisted.",
        "reset_filter": "Restore the default filter (deck + pi_rpc, running only).",
        "set_view": "Switch the open session's view to `value`: transcript, log or screen (log and screen are for process sessions).",
    });
    s["x-path-language"] = json!(
        "`$` (data model) or `item` (template item), then `.key` / `[index]` segments. Conditions: `path` or `!path`. Strings interpolate `{{ path }}`. `nursery ui check` warns about paths that are not in `x-data-model` (for `item`, in the items of the template's `match.kind`)."
    );
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::PRIMITIVES;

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
