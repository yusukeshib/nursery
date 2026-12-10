//! Typed props of every primitive, actions and templates.
//!
//! These types are the source of the JSON Schema printed by `pi-deck schema`
//! (doc comments become descriptions), and validation deserializes node props
//! into them.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Spacing in logical pixels.
pub type Px = f32;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Align {
    Start,
    Center,
    End,
    Stretch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Justify {
    Start,
    Center,
    End,
    Between,
}

/// Theme colors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Tone {
    Default,
    Muted,
    Accent,
    Success,
    Warning,
    Danger,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TextSize {
    Xs,
    Sm,
    Md,
    Lg,
    Xl,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Weight {
    Normal,
    Medium,
    Bold,
}

/// Layout props shared by `row`, `column`, `scroll` and `bubble`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ContainerProps {
    /// Space between children.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gap: Option<Px>,
    /// Inner padding on all sides.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub padding: Option<Px>,
    /// Take the remaining space of the parent along its main axis.
    #[serde(default)]
    pub grow: bool,
    /// Cross-axis alignment of children.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub align: Option<Align>,
    /// Main-axis distribution of children.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub justify: Option<Justify>,
    /// Draw a border.
    #[serde(default)]
    pub border: bool,
    /// Background tone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background: Option<Tone>,
    /// Fixed width in logical pixels.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<Px>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    Row,
    Column,
}

/// A container that runs an action when clicked (e.g. a list row). Inside a
/// template the action sees the template's `item`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PressableProps {
    pub action: ActionSpec,
    /// Condition (`path` or `!path`); highlighted as selected while it holds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected: Option<String>,
    /// Layout direction of the children (default `column`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direction: Option<Direction>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gap: Option<Px>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub padding: Option<Px>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub align: Option<Align>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub justify: Option<Justify>,
    #[serde(default)]
    pub border: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<Px>,
}

impl PressableProps {
    /// The layout part, as for `row` / `column`.
    pub fn container(&self) -> ContainerProps {
        ContainerProps {
            gap: self.gap,
            padding: self.padding,
            grow: false,
            align: self.align,
            justify: self.justify,
            border: self.border,
            background: None,
            width: self.width,
        }
    }
}

/// A drop-down choice. Its selected value is `$.input.<id>` (`""` while
/// nothing is selected).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SelectProps {
    /// Path to an array of options (normally `$.hosts`). Strings are used as
    /// is; other values as their JSON text.
    pub options: String,
    /// Value selected while nothing has been chosen, if it is an option
    /// (`{{ path }}` interpolation).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<String>,
    #[serde(default)]
    pub grow: bool,
    /// Action run when the user picks a value (the new value is
    /// `$.input.<id>`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub change: Option<ActionSpec>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TextProps {
    /// Text with `{{ path }}` interpolation.
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<TextSize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<Tone>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weight: Option<Weight>,
    #[serde(default)]
    pub italic: bool,
    /// Monospace font.
    #[serde(default)]
    pub mono: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MarkdownProps {
    /// Markdown source with `{{ path }}` interpolation.
    pub text: String,
    /// Render single newlines as line breaks (outside code blocks), as chat
    /// replies usually mean them. Default: Markdown rules (soft breaks join
    /// lines).
    #[serde(default)]
    pub breaks: bool,
}

/// A container whose first child is the header (always shown; clicking it
/// toggles) and whose other children are the body, shown while open. The
/// open state is kept per node id (per list item inside templates).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CollapsibleProps {
    /// Condition (`path` or `!path`) for being open until the user toggles
    /// it. Default: closed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open: Option<String>,
    /// Space between the header and the body children.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gap: Option<Px>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub padding: Option<Px>,
    #[serde(default)]
    pub border: bool,
    /// Border color tone (with `border`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tone: Option<Tone>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background: Option<Tone>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BubbleSide {
    /// Aligned to the left (assistant).
    Start,
    /// Aligned to the right (user).
    End,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BubbleProps {
    /// Which side the bubble sits on.
    #[serde(default = "default_side")]
    pub side: BubbleSide,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tone: Option<Tone>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gap: Option<Px>,
}

fn default_side() -> BubbleSide {
    BubbleSide::Start
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct VirtualListProps {
    /// Path to an array (normally `$.current.items`). Each element is rendered
    /// with the first matching template; elements without one render as raw
    /// JSON.
    pub items: String,
    /// Keep the view scrolled to the end while new items arrive.
    #[serde(default = "yes")]
    pub follow_tail: bool,
    /// Space between items.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gap: Option<Px>,
    /// Inner padding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub padding: Option<Px>,
    #[serde(default = "yes")]
    pub grow: bool,
}

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TextareaProps {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<String>,
    /// Action run on Enter (Shift+Enter inserts a newline). Its `input` defaults
    /// to this textarea.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submit: Option<ActionSpec>,
    /// Grow with content up to this many rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_rows: Option<u32>,
    #[serde(default)]
    pub grow: bool,
    /// Focus this textarea when the window opens and when a session is
    /// opened (the first one in layout order wins).
    #[serde(default)]
    pub autofocus: bool,
    /// Condition (`path` or `!path`); the textarea is disabled (and its
    /// `submit` does not run) while it holds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disabled: Option<String>,
    /// Initial text (`{{ path }}` interpolation), set when the textarea is
    /// created, e.g. `{{ $.filter.query }}`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    /// Action run after every edit by the user (the text is
    /// `$.input.<id>`), e.g. `set_filter`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub change: Option<ActionSpec>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ButtonVariant {
    Primary,
    Secondary,
    Ghost,
    Danger,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ButtonProps {
    /// Label with `{{ path }}` interpolation.
    pub label: String,
    pub action: ActionSpec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variant: Option<ButtonVariant>,
    /// Condition (`path` or `!path`); the button is disabled while it holds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disabled: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RawJsonProps {
    /// Path to the value to show as pretty-printed JSON.
    pub value: String,
    /// Show at most this many lines.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_lines: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BadgeProps {
    /// Text with `{{ path }}` interpolation.
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tone: Option<Tone>,
}

/// Action names known to this build.
pub const ACTIONS: &[&str] = &[
    "send_prompt",
    "abort",
    "open_session",
    "new_session",
    "stop_session",
    "send_rpc",
    "set_filter",
    "toggle_filter",
    "reset_filter",
    "set_view",
];

/// Views of the open session `set_view` accepts.
pub const VIEWS: &[&str] = &["transcript", "log", "screen"];

/// An action: a name, or an object with arguments.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum ActionSpec {
    /// Just the action name.
    Name(String),
    Full(Box<ActionCall>),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ActionCall {
    /// One of: send_prompt, abort, open_session, new_session, stop_session,
    /// send_rpc, set_filter, toggle_filter, reset_filter, set_view.
    pub name: String,
    /// `send_prompt`: id of the textarea whose text is sent (and cleared).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<String>,
    /// `send_rpc`: the command to send. Strings are interpolated; a string
    /// that is exactly one `{{ path }}` takes the bound JSON value. The `id`
    /// is assigned by pi-deck.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rpc: Option<Value>,
    /// `new_session`: babysit host (`local`, `ts://<name>`, ...);
    /// `open_session` / `stop_session`: host of `session` (default `local`).
    /// `{{ path }}` interpolation, e.g. `{{ $.input.new-host }}`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// `open_session` / `stop_session`: session id (`{{ path }}`
    /// interpolation). Without it the template `item`'s `host` and `id` are
    /// used; `stop_session` falls back to the open session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// `new_session`: working directory on the host (`{{ path }}`
    /// interpolation; empty means the host's default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// `set_filter` / `toggle_filter`: the filter field (query, hosts,
    /// kinds, running_only, namespace).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    /// `set_filter`: the new value (`{{ path }}` interpolation; lists are
    /// comma-separated, `hosts` takes `all` for every host);
    /// `toggle_filter`: the kind or host to add or remove; `set_view`:
    /// transcript, log or screen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
}

impl ActionSpec {
    pub fn name(&self) -> &str {
        match self {
            ActionSpec::Name(n) => n,
            ActionSpec::Full(c) => &c.name,
        }
    }
    pub fn input(&self) -> Option<&str> {
        match self {
            ActionSpec::Name(_) => None,
            ActionSpec::Full(c) => c.input.as_deref(),
        }
    }
    pub fn rpc(&self) -> Option<&Value> {
        match self {
            ActionSpec::Name(_) => None,
            ActionSpec::Full(c) => c.rpc.as_ref(),
        }
    }
    pub fn call(&self) -> Option<&ActionCall> {
        match self {
            ActionSpec::Name(_) => None,
            ActionSpec::Full(c) => Some(c.as_ref()),
        }
    }
}

/// When a template applies to a transcript item.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TemplateMatch {
    /// Item kind: user, assistant, message, tool, extension_ui, raw, text,
    /// notice (transcript items), session (`$.sessions` rows), or `*`.
    pub kind: String,
    /// For `raw` items: the record `type`. For `message` items: the role.
    #[serde(default, rename = "type", skip_serializing_if = "Option::is_none")]
    pub record_type: Option<String>,
    /// Extra condition (`path` or `!path`, usually on `item`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<String>,
}
