//! The data model `$` that bindings read, and its shape.
//!
//! The types below describe `$` for the JSON Schema (`x-data-model` in
//! `nursery schema`) and for the checker: [`shape`] turns their schema
//! into a [`Shape`], which [`super::check()`] resolves every `$.` and `item.`
//! path against. They are not used to build `$`: the engine builds it as
//! JSON (`engine::Engine::data`, the reducer's and the session list's
//! `to_value`), and the window adds `input`, `ui`, `deck.new_session` and
//! `deck.rename`. A test (`tests/data_model.rs`) compares the two.
//!
//! List items carry a `kind` (the template `match.kind`): the item types
//! are enums tagged by `kind`, so an `item.` path resolves against the
//! fields of the kinds its template matches.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

use schemars::{JsonSchema, schema_for};
use serde_json::{Map, Value};

use super::check::Issue;
use super::path::Segment;

/// The data bindings evaluate against (`$`).
#[allow(dead_code)]
#[derive(JsonSchema)]
pub struct DataModel {
    /// The open session.
    session: SessionData,
    /// The open session's transcript.
    current: CurrentData,
    /// Text of each textarea and the value of each select, by node id (set
    /// by the window).
    input: BTreeMap<String, String>,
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
    /// Definition load status (set by the window).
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
    /// none, connecting, loading (a read-only backlog is being read),
    /// live, reconnecting, exited, error.
    status: String,
    /// Human-readable status, e.g. `reconnecting from offset 1234`,
    /// `loading history… 40%` or `session exited (killed, exit code 143)`.
    status_text: String,
    /// reconnecting: the offset it resumes from.
    reconnect_offset: Option<u64>,
    /// exited: babysit state and exit code.
    exit_state: Option<String>,
    exit_code: Option<i64>,
    /// error: what failed (status or attach).
    error: Option<String>,
}

/// A row of `$.sessions`; `kind` picks the template.
// Only for the schema: never built.
#[allow(dead_code, clippy::large_enum_variant)]
#[derive(JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum SessionRowData {
    /// The heading of a host's section.
    Host {
        /// `host:<host>`.
        key: String,
        host: String,
        /// The host as the sidebar names it (`This Mac`, node name, ...).
        label: String,
        /// The host is `local`.
        local: bool,
        /// The section is closed (its sessions are left out).
        collapsed: bool,
        /// The host's sessions that pass the filter, and whether there
        /// are none.
        count: u64,
        empty: bool,
    },
    /// A session.
    Session {
        /// `host/id`.
        key: String,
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
        /// The babysit list row as is. Only when the definition reads it
        /// (see ui-definition.md).
        raw: Option<Value>,
    },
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
    /// A Stop waiting for its confirming click.
    confirm_stop: Option<ConfirmStopData>,
    /// The new-session sheet is open (set by the window).
    new_session: Option<NewSessionData>,
    /// The Rename sheet is open (set by the window).
    rename: Option<RenameData>,
}

#[allow(dead_code)]
#[derive(JsonSchema)]
struct ConfirmStopData {
    host: String,
    id: String,
    /// deck, pi_rpc or process.
    kind: String,
}

#[allow(dead_code)]
#[derive(JsonSchema)]
struct NewSessionData {
    /// The host the session starts on, and its sidebar name.
    host: String,
    label: String,
}

#[allow(dead_code)]
#[derive(JsonSchema)]
struct RenameData {
    /// The session being renamed.
    host: String,
    id: String,
    /// Its title, else its id.
    label: String,
    /// Its title, null without one.
    title: Option<String>,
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
    /// One entry per known host, e.g. for a menu's `for_each`.
    host_items: Vec<HostItemData>,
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
struct HostItemData {
    host: String,
    /// The host as the sidebar names it.
    label: String,
    /// The filter names this host.
    checked: bool,
}

#[allow(dead_code)]
#[derive(JsonSchema)]
struct LogData {
    /// The last lines, escapes stripped.
    lines: Vec<LogLineData>,
    count: u64,
    /// Lines dropped from the front (at most 5000 are kept).
    dropped: u64,
    truncated: bool,
}

#[allow(dead_code)]
#[derive(JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum LogLineData {
    /// A line of a process's output.
    LogLine { key: u64, text: String },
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
    /// A run is active (between agent_start and agent_settled).
    streaming: bool,
    /// Last `get_state` data from pi.
    state: Value,
    /// What extensions set with setStatus / setWidget / setTitle.
    extension: ExtensionData,
    /// Pending steering and follow-up messages (`queue_update`).
    queue: QueueData,
    /// How far the items moved down in `items` since the session opened,
    /// by loading earlier output (negative when only the `earlier` row
    /// went): clients keep their scroll position with it.
    prepended: i64,
}

#[allow(dead_code)]
#[derive(JsonSchema)]
struct ExtensionData {
    /// From setStatus.
    statuses: Vec<StatusData>,
    /// The status texts joined with ` · `.
    status_text: String,
    /// From setWidget.
    widgets: Vec<WidgetData>,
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
struct StatusData {
    key: String,
    text: String,
}

#[allow(dead_code)]
#[derive(JsonSchema)]
struct WidgetData {
    key: String,
    lines: Vec<String>,
    /// aboveEditor or belowEditor.
    placement: String,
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

/// A transcript item; `kind` picks the template and decides the other
/// fields. `key` is stable.
// Only for the schema: never built.
#[allow(dead_code, clippy::large_enum_variant)]
#[derive(JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum ItemData {
    /// Output not loaded yet before a read-only transcript (the first
    /// item; loaded when scrolled to).
    Earlier {
        /// Always `earlier`.
        key: String,
        /// The earlier output is being read.
        loading: bool,
    },
    User {
        key: u64,
        text: String,
    },
    Assistant {
        key: u64,
        /// Has text, thinking or an error, or is streaming (false for a
        /// message that only holds tool calls).
        has_content: bool,
        text: String,
        thinking: String,
        /// The content blocks (`{type: text|thinking|toolCall, ...}`).
        /// Only when the definition reads them (see ui-definition.md).
        blocks: Option<Vec<Value>>,
        /// Still streaming.
        streaming: bool,
        /// Created mid-stream before its message_start was seen.
        placeholder: bool,
        stop_reason: Option<String>,
        error: Option<String>,
    },
    /// Another message (system, bashExecution, custom, ...).
    Message {
        key: u64,
        role: String,
        text: String,
        /// The record.
        record: Value,
    },
    Tool {
        key: u64,
        tool_call_id: String,
        tool_name: String,
        /// The arguments (`Null` while they stream). Only when the
        /// definition reads them (see ui-definition.md).
        args: Option<Value>,
        /// The arguments as pretty JSON, or the streamed argument text.
        args_text: String,
        /// One-line description from the arguments (command, path, ...).
        summary: String,
        /// streaming, pending, running, done, error, interrupted.
        status: String,
        /// `running…`, `1.2 s`, `error · 85 ms`, `interrupted`, ...
        status_text: String,
        /// Not finished yet.
        running: bool,
        /// Finished (done, error or interrupted).
        done: bool,
        interrupted: bool,
        /// Finished without an error.
        succeeded: bool,
        /// The latest partial result as sent by pi. Only when the
        /// definition reads it (see ui-definition.md).
        partial: Option<Value>,
        /// The final result as sent by pi, when the definition reads
        /// `result`. When it reads only `result.content` with an `images`
        /// node, `{"content": [...]}` with just the image blocks, and absent
        /// without images (see ui-definition.md).
        result: Option<Value>,
        /// Text of the result (or partial result), at most 200 lines.
        result_text: String,
        /// First line of the result text.
        result_preview: String,
        /// The result is an error.
        is_error: bool,
        duration_ms: Option<u64>,
        /// `85 ms`, `1.2 s`.
        duration: Option<String>,
        /// shell, file, agent or other, with one flag per kind.
        tool_kind: String,
        kind_shell: bool,
        kind_file: bool,
        kind_agent: bool,
        kind_other: bool,
        /// edit: the changes as `- old` / `+ new` lines.
        diff_text: String,
        has_diff: bool,
        /// The result has image blocks (show them with an `images` node on
        /// `item.result.content`).
        has_images: bool,
    },
    /// A dialog an extension asked for (`extension_ui_request`).
    ExtensionUi {
        key: u64,
        /// The request id the response must carry.
        request_id: String,
        /// select, confirm, input, editor, ...
        method: String,
        /// Request fields.
        title: Value,
        message: Value,
        options: Value,
        /// The options joined with ` · `.
        options_text: String,
        /// input: the request's `placeholder`.
        input_placeholder: Value,
        prefill: Value,
        timeout_ms: Value,
        /// How nursery answered (`cancelled`, ...), null while pending.
        response: Option<String>,
        pending: bool,
        /// The request record.
        record: Value,
    },
    /// Records shown as JSON: consecutive unknown records of one type are
    /// grouped.
    Raw {
        key: u64,
        /// The record type.
        #[serde(rename = "type")]
        record_type: Value,
        /// Why it is shown raw.
        reason: String,
        /// How many records, whether more than one, all of them and the
        /// last one.
        count: u64,
        grouped: bool,
        records: Vec<Value>,
        record: Value,
    },
    /// A line that is not JSON.
    Text {
        key: u64,
        text: String,
    },
    /// A message from nursery (e.g. a failed command).
    Notice {
        key: u64,
        /// info, warning, error, with one flag per level.
        level: String,
        is_warning: bool,
        is_info: bool,
        is_error: bool,
        text: String,
    },
}

#[allow(dead_code)]
#[derive(JsonSchema)]
struct UiData {
    /// `ok` or `error`.
    status: String,
    /// Errors of the last failed load.
    errors: Vec<Issue>,
}

// ---------------------------------------------------------------------------
// Shape

/// What a JSON Schema says a value looks like, as far as paths go.
#[derive(Debug, Clone, PartialEq)]
pub enum Shape {
    /// Any JSON (e.g. a raw record): paths below it are not checked.
    Any,
    /// A string, number or boolean (JSON Schema type names; `null` is
    /// allowed everywhere and left out).
    Leaf(BTreeSet<String>),
    /// An object with these keys. `kind`: the constant `kind` of a list
    /// item.
    Object {
        kind: Option<String>,
        fields: BTreeMap<String, Shape>,
    },
    /// An object with any keys (e.g. `$.input`).
    Map(Box<Shape>),
    Array(Box<Shape>),
    /// One of these (the kinds of a list item).
    Union(Vec<Shape>),
}

static ANY: Shape = Shape::Any;

/// The shape of `$`.
pub fn shape() -> &'static Shape {
    static SHAPE: LazyLock<Shape> = LazyLock::new(|| {
        let schema = serde_json::to_value(schema_for!(DataModel)).expect("schema");
        Shape::from_schema(&schema)
    });
    &SHAPE
}

/// Why a path does not resolve.
#[derive(Debug, Clone, PartialEq)]
pub struct Miss {
    /// The segments that resolved (the parent of the missing one).
    pub resolved: usize,
    pub reason: MissReason,
}

#[derive(Debug, Clone, PartialEq)]
pub enum MissReason {
    /// No such key; the keys there are.
    UnknownKey { key: String, keys: Vec<String> },
    /// A key on a list, or an index on an object.
    WrongSegment { expected: &'static str },
    /// A segment below a string, number or boolean.
    Scalar,
}

impl Shape {
    /// Builds the shape of a JSON Schema (with its `$defs`).
    pub fn from_schema(schema: &Value) -> Shape {
        let defs = schema
            .get("$defs")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        Self::build(schema, &defs, 0)
    }

    fn build(schema: &Value, defs: &Map<String, Value>, depth: usize) -> Shape {
        let Some(o) = schema.as_object() else {
            return Shape::Any;
        };
        if depth > 32 {
            return Shape::Any;
        }
        if let Some(r) = o.get("$ref").and_then(Value::as_str) {
            let name = r.rsplit('/').next().unwrap_or_default();
            return match defs.get(name) {
                Some(d) => Self::build(d, defs, depth + 1),
                None => Shape::Any,
            };
        }
        for key in ["anyOf", "oneOf"] {
            if let Some(variants) = o.get(key).and_then(Value::as_array) {
                let mut shapes: Vec<Shape> = variants
                    .iter()
                    .filter(|v| v.get("type").and_then(Value::as_str) != Some("null"))
                    .map(|v| Self::build(v, defs, depth + 1))
                    .collect();
                return match shapes.len() {
                    1 => shapes.remove(0),
                    _ if shapes.contains(&Shape::Any) => Shape::Any,
                    _ => Shape::Union(shapes),
                };
            }
        }
        let types: BTreeSet<String> = match o.get("type") {
            Some(Value::String(t)) => [t.clone()].into(),
            Some(Value::Array(a)) => a.iter().filter_map(Value::as_str).map(Into::into).collect(),
            _ => BTreeSet::new(),
        };
        let types: BTreeSet<String> = types.into_iter().filter(|t| t != "null").collect();
        if let Some(props) = o.get("properties").and_then(Value::as_object) {
            let kind = props
                .get("kind")
                .and_then(|k| k.get("const").or_else(|| k.get("enum")?.get(0)))
                .and_then(Value::as_str)
                .map(str::to_owned);
            let fields = props
                .iter()
                .map(|(k, v)| (k.clone(), Self::build(v, defs, depth + 1)))
                .collect();
            return Shape::Object { kind, fields };
        }
        if types.contains("array") {
            return Shape::Array(Box::new(match o.get("items") {
                Some(items) => Self::build(items, defs, depth + 1),
                None => Shape::Any,
            }));
        }
        if types.contains("object") {
            return match o.get("additionalProperties") {
                Some(v @ Value::Object(_)) => Shape::Map(Box::new(Self::build(v, defs, depth + 1))),
                _ => Shape::Any,
            };
        }
        if types.is_empty() {
            Shape::Any
        } else {
            Shape::Leaf(types)
        }
    }

    /// The field `key` of an object shape.
    pub fn field(&self, key: &str) -> Option<&Shape> {
        match self {
            Shape::Object { fields, .. } => fields.get(key),
            _ => None,
        }
    }

    /// The item shape of a list shape (`Any` for anything else).
    pub fn items(&self) -> &Shape {
        match self {
            Shape::Array(items) => items,
            _ => &ANY,
        }
    }

    /// The shape at `segments` below this one, if they resolve (`Any`
    /// below `Any`; the first variant that resolves in a union).
    pub fn at(&self, segments: &[Segment]) -> Option<&Shape> {
        let Some((seg, rest)) = segments.split_first() else {
            return Some(self);
        };
        match (self, seg) {
            (Shape::Any, _) => Some(&ANY),
            (Shape::Object { fields, .. }, Segment::Key(k)) => fields.get(k)?.at(rest),
            (Shape::Map(inner), Segment::Key(_)) | (Shape::Array(inner), Segment::Index(_)) => {
                inner.at(rest)
            }
            (Shape::Union(variants), _) => variants.iter().find_map(|v| v.at(segments)),
            _ => None,
        }
    }

    /// The variants of a list item shape whose `kind` is `kind` (every
    /// variant for `*`).
    pub fn variants(&self, kind: &str) -> Vec<&Shape> {
        let all: Vec<&Shape> = match self {
            Shape::Union(v) => v.iter().collect(),
            other => vec![other],
        };
        all.into_iter()
            .filter(|s| {
                kind == "*" || matches!(s, Shape::Object { kind: Some(k), .. } if k == kind)
            })
            .collect()
    }

    /// Resolves `segments` below this shape.
    pub fn resolve(&self, segments: &[Segment]) -> Result<(), Miss> {
        self.resolve_from(segments, 0)
    }

    fn resolve_from(&self, segments: &[Segment], at: usize) -> Result<(), Miss> {
        let Some(seg) = segments.get(at) else {
            return Ok(());
        };
        let miss = |reason| {
            Err(Miss {
                resolved: at,
                reason,
            })
        };
        match (self, seg) {
            (Shape::Any, _) => Ok(()),
            (Shape::Leaf(_), _) => miss(MissReason::Scalar),
            (Shape::Object { fields, .. }, Segment::Key(k)) => match fields.get(k) {
                Some(s) => s.resolve_from(segments, at + 1),
                None => miss(MissReason::UnknownKey {
                    key: k.clone(),
                    keys: fields.keys().cloned().collect(),
                }),
            },
            (Shape::Object { .. } | Shape::Map(_), Segment::Index(_)) => {
                miss(MissReason::WrongSegment { expected: "a key" })
            }
            (Shape::Map(inner), Segment::Key(_)) => inner.resolve_from(segments, at + 1),
            (Shape::Array(inner), Segment::Index(_)) => inner.resolve_from(segments, at + 1),
            (Shape::Array(_), Segment::Key(_)) => miss(MissReason::WrongSegment {
                expected: "an index `[n]`",
            }),
            (Shape::Union(variants), _) => {
                let mut misses = Vec::new();
                for v in variants {
                    match v.resolve_from(segments, at) {
                        Ok(()) => return Ok(()),
                        Err(m) => misses.push(m),
                    }
                }
                Err(merge(misses).unwrap_or(Miss {
                    resolved: at,
                    reason: MissReason::Scalar,
                }))
            }
        }
    }
}

/// The shape at `segments` in the first of `shapes` where they resolve.
pub fn at<'a>(shapes: &[&'a Shape], segments: &[Segment]) -> Option<&'a Shape> {
    shapes.iter().find_map(|s| s.at(segments))
}

/// The item shapes of the lists in `$` whose items have a `kind` (the
/// lists templates render: transcript items, session rows, log lines).
pub fn list_items() -> &'static [&'static Shape] {
    static LISTS: LazyLock<Vec<&'static Shape>> = LazyLock::new(|| {
        let mut out = Vec::new();
        collect_lists(shape(), &mut out);
        out
    });
    &LISTS
}

fn collect_lists(s: &'static Shape, out: &mut Vec<&'static Shape>) {
    match s {
        Shape::Array(items) => {
            let kinded = items
                .variants("*")
                .iter()
                .any(|v| matches!(v, Shape::Object { kind: Some(_), .. }));
            if kinded {
                out.push(items);
            }
            collect_lists(items, out);
        }
        Shape::Object { fields, .. } => fields.values().for_each(|f| collect_lists(f, out)),
        Shape::Map(inner) => collect_lists(inner, out),
        Shape::Union(variants) => variants.iter().for_each(|v| collect_lists(v, out)),
        Shape::Any | Shape::Leaf(_) => {}
    }
}

/// Resolves `segments` against any of `shapes`: the first that resolves
/// wins; else the miss that got furthest (unknown keys merged).
pub fn resolve_any(shapes: &[&Shape], segments: &[Segment]) -> Result<(), Miss> {
    let mut misses = Vec::new();
    for s in shapes {
        match s.resolve(segments) {
            Ok(()) => return Ok(()),
            Err(m) => misses.push(m),
        }
    }
    match merge(misses) {
        Some(m) => Err(m),
        None => Ok(()),
    }
}

/// The miss that resolved most segments; unknown-key misses at the same
/// depth merge their keys.
fn merge(misses: Vec<Miss>) -> Option<Miss> {
    let deepest = misses.iter().map(|m| m.resolved).max()?;
    let mut at: Vec<Miss> = misses
        .into_iter()
        .filter(|m| m.resolved == deepest)
        .collect();
    let mut keys = BTreeSet::new();
    let mut key = None;
    for m in &at {
        if let MissReason::UnknownKey { key: k, keys: ks } = &m.reason {
            key = Some(k.clone());
            keys.extend(ks.iter().cloned());
        }
    }
    Some(match key {
        Some(key) => Miss {
            resolved: deepest,
            reason: MissReason::UnknownKey {
                key,
                keys: keys.into_iter().collect(),
            },
        },
        None => at.remove(0),
    })
}

/// The key in `keys` closest to `key` (edit distance), if close enough to
/// be a likely typo.
pub fn nearest<'a>(key: &str, keys: &'a [String]) -> Option<&'a str> {
    let limit = (key.chars().count() / 3).max(2);
    keys.iter()
        .map(|k| (distance(key, k), k))
        .filter(|(d, _)| *d <= limit)
        .min_by_key(|(d, _)| *d)
        .map(|(_, k)| k.as_str())
}

/// Levenshtein distance.
fn distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut prev = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cur = row[j + 1];
            row[j + 1] = (prev + usize::from(ca != *cb)).min(row[j] + 1).min(cur + 1);
            prev = cur;
        }
    }
    row[b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::DATA_ROOTS;
    use crate::ui::path::Path;

    fn resolve(path: &str) -> Result<(), Miss> {
        let p = Path::parse(path).unwrap();
        shape().resolve(&p.segments)
    }

    #[test]
    fn data_roots_are_the_model_keys() {
        let Shape::Object { fields, .. } = shape() else {
            panic!("{:?}", shape())
        };
        let mut roots: Vec<&str> = DATA_ROOTS.to_vec();
        roots.sort_unstable();
        assert_eq!(fields.keys().map(String::as_str).collect::<Vec<_>>(), roots);
    }

    #[test]
    fn paths_resolve_through_lists_options_and_kinds() {
        for ok in [
            "$.session.can_stop",
            "$.current.prepended",
            "$.current.items[0].tool_name",
            "$.current.items[0].result.content",
            "$.current.state.model.id",
            "$.sessions[0].collapsed",
            "$.sessions[0].raw.cmd",
            "$.deck.notice.text",
            "$.deck.rename.title",
            "$.deck.confirm_stop.kind",
            "$.filter.host_items[1].checked",
            "$.input.anything",
            "$.log.lines[3].text",
            "$.ui.errors[0].pointer",
        ] {
            assert_eq!(resolve(ok), Ok(()), "{ok}");
        }
        let unknown = |path: &str| match resolve(path) {
            Err(Miss {
                reason: MissReason::UnknownKey { key, keys },
                resolved,
            }) => {
                let near = nearest_owned(&key, &keys);
                (resolved, key, near)
            }
            other => panic!("{path}: {other:?}"),
        };
        assert_eq!(
            unknown("$.session.can_stopp"),
            (1, "can_stopp".into(), Some("can_stop".into()))
        );
        assert_eq!(
            unknown("$.current.items[0].tool_nam"),
            (3, "tool_nam".into(), Some("tool_name".into()))
        );
        assert!(matches!(
            resolve("$.session.id.x"),
            Err(Miss {
                reason: MissReason::Scalar,
                resolved: 2
            })
        ));
        assert!(matches!(
            resolve("$.hosts.first"),
            Err(Miss {
                reason: MissReason::WrongSegment { .. },
                ..
            })
        ));
        // Item kinds.
        let items = shape()
            .field("current")
            .unwrap()
            .field("items")
            .unwrap()
            .items();
        assert_eq!(list_items().len(), 3, "transcript, sessions, log lines");
        let tool = items.variants("tool");
        assert_eq!(tool.len(), 1);
        let seg = |p: &str| Path::parse(p).unwrap().segments;
        assert_eq!(resolve_any(&tool, &seg("item.tool_name")), Ok(()));
        assert!(resolve_any(&tool, &seg("item.thinking")).is_err());
        assert_eq!(
            resolve_any(&items.variants("*"), &seg("item.thinking")),
            Ok(())
        );
        assert!(items.variants("nope").is_empty());
    }

    fn nearest_owned(key: &str, keys: &[String]) -> Option<String> {
        nearest(key, keys).map(str::to_owned)
    }

    #[test]
    fn nearest_keys() {
        let keys: Vec<String> = ["can_stop", "can_abort", "connected"]
            .map(String::from)
            .to_vec();
        assert_eq!(nearest("can_stopp", &keys), Some("can_stop"));
        assert_eq!(nearest("conected", &keys), Some("connected"));
        assert_eq!(nearest("title", &keys), None);
    }
}
