//! Pure conversation reducer: `apply(&mut Transcript, Line)`.
//!
//! Nothing that arrives is silently dropped: records without a dedicated
//! item become [`ItemBody::Raw`], non-JSON lines become [`ItemBody::Text`].
//! Records that only change state (run lifecycle, the steering / follow-up
//! queue, extension status and widgets) update [`Transcript`] fields instead
//! of adding items.
//!
//! Tool calls: a tool item ([`ItemBody::Tool`]) is created as soon as the
//! assistant starts streaming a tool-call block (`toolcall_start`), or from
//! the final message's tool-call blocks, and is then followed by
//! `tool_execution_*` events and the `toolResult` message, all correlated by
//! `toolCallId`. The assistant message keeps its tool-call blocks too.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Map, Value, json};

use crate::protocol::{
    AssistantEvent, Content, ContentBlock, ExtensionUiRequest, Kind, Line, Message, QueueUpdate,
    Record, ToolExecution,
};
use crate::ui::DataUses;

/// Item revisions, unique in the process (across transcripts).
static NEXT_REV: AtomicU64 = AtomicU64::new(1);

fn next_rev() -> u64 {
    NEXT_REV.fetch_add(1, Ordering::Relaxed)
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Transcript {
    pub items: Vec<Item>,
    /// A run is active (between `agent_start` and `agent_settled`).
    pub streaming: bool,
    /// Last `get_state` data.
    pub state: Option<Value>,
    /// Extension `setStatus` / `setWidget` / `setTitle` state.
    pub extension: ExtensionState,
    /// Pending steering and follow-up messages (`queue_update`).
    pub queue: Queue,
    /// Index of the message between its `message_start` and `message_end`.
    in_flight: Option<usize>,
    /// What new items' keys derive from (see [`Transcript::set_source`]).
    source: u64,
    /// Items keyed from `source` so far.
    sub: u64,
}

/// What extensions set through fire-and-forget UI requests.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ExtensionState {
    /// `setStatus` texts by `statusKey`.
    pub statuses: BTreeMap<String, String>,
    /// `setWidget` lines by `widgetKey`.
    pub widgets: BTreeMap<String, Widget>,
    /// Last `setTitle`.
    pub title: Option<String>,
    /// Last info `notify` (a transient toast in pi).
    pub toast: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Widget {
    pub lines: Vec<String>,
    /// `widgetPlacement: "belowEditor"` (default is above the editor).
    pub below: bool,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Queue {
    pub steering: Vec<String>,
    pub follow_up: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct Item {
    /// Unique per transcript; used as the list key in the UI. Derived from
    /// the source of the update that created the item (see
    /// [`Transcript::set_source`]), so a transcript rebuilt from the same
    /// lines gives the same items the same keys.
    pub key: u64,
    /// Changed only by [`Transcript`]'s methods, which give the item a new
    /// [`Item::rev`] whenever they change it.
    pub body: ItemBody,
    rev: u64,
}

/// Items are equal when their content is; the revision is bookkeeping.
impl PartialEq for Item {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key && self.body == other.body
    }
}

impl Item {
    /// Changes whenever the transcript changes the item, and is unique in
    /// the process: an item with the same key and revision as before is
    /// unchanged, so its [`Item::to_value`] can be reused.
    pub fn rev(&self) -> u64 {
        self.rev
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ItemBody {
    User {
        text: String,
    },
    Assistant {
        blocks: Vec<Block>,
        /// Still streaming (no `message_end` yet).
        streaming: bool,
        /// Created by a `message_update` without a known `message_start`
        /// (the run was already streaming when we synced).
        placeholder: bool,
        stop_reason: Option<String>,
        error: Option<String>,
    },
    /// Any other message role (system, bashExecution, custom, ...).
    Message {
        role: String,
        text: String,
        raw: Value,
    },
    /// A tool call and its execution.
    Tool(Box<ToolItem>),
    /// An extension dialog (`select`, `confirm`, `input`, `editor`). pi
    /// waits for an `extension_ui_response` with `request_id`.
    ExtensionDialog {
        request_id: String,
        method: String,
        raw: Value,
        /// How we answered (`cancelled`, ...), once we have.
        response: Option<String>,
    },
    /// Records shown as JSON. Consecutive unknown records of the same type
    /// are grouped: `records` holds all of them, in order.
    Raw {
        records: Vec<Value>,
        reason: String,
    },
    Text {
        text: String,
    },
    Notice {
        level: NoticeLevel,
        text: String,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct ToolItem {
    /// Empty while unknown (a tool-call block seen mid-stream without its
    /// `toolcall_start`).
    pub tool_call_id: String,
    pub tool_name: String,
    /// Key of the assistant item and content index of the tool-call block
    /// this item was created from.
    pub block: Option<(u64, usize)>,
    /// Argument JSON text as streamed (`toolcall_delta`).
    pub args_stream: String,
    /// Final arguments (`toolcall_end`, the final message, or the execution
    /// events); `Null` while only streamed text is known.
    pub args: Value,
    pub phase: ToolPhase,
    pub partial: Option<Value>,
    pub result: Option<Value>,
    pub is_error: bool,
    pub duration_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolPhase {
    /// The assistant is streaming the arguments.
    Streaming,
    /// Arguments complete, execution not started.
    Pending,
    Running,
    Done,
    /// The run ended (abort, exit) before the tool finished or started.
    Interrupted,
}

impl ToolPhase {
    pub fn is_finished(self) -> bool {
        matches!(self, ToolPhase::Done | ToolPhase::Interrupted)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeLevel {
    Info,
    Warning,
    Error,
}

impl NoticeLevel {
    fn as_str(self) -> &'static str {
        match self {
            NoticeLevel::Info => "info",
            NoticeLevel::Warning => "warning",
            NoticeLevel::Error => "error",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Block {
    Text(String),
    Thinking(String),
    ToolCall {
        id: String,
        name: String,
        /// Streamed argument JSON text, or the final arguments serialized.
        arguments: String,
    },
    Other(Value),
}

/// A streamed change to a tool-call block, applied to its tool item.
struct ToolBlockChange {
    block: (u64, usize),
    id: String,
    name: String,
    delta: String,
    /// `toolcall_end`: the final arguments.
    final_args: Option<Value>,
}

impl Transcript {
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets what the keys of the next new items derive from: `source`
    /// (shifted left by [`SUB_BITS`]) plus a count of the items created from
    /// it. Callers use an odd `2 * offset + 1` for the line starting at
    /// `offset`, and even numbers for updates between lines, so the same
    /// line keys its items the same in every rebuild. Without calls the keys
    /// are 0, 1, 2, ... A source must not be revisited after another one
    /// created items.
    pub fn set_source(&mut self, source: u64) {
        if source != self.source {
            self.source = source;
            self.sub = 0;
        }
    }

    /// The current key source (see [`Transcript::set_source`]).
    pub fn source(&self) -> u64 {
        self.source
    }

    fn push(&mut self, body: ItemBody) -> usize {
        let key = (self.source << SUB_BITS) | self.sub.min(SUB_MASK);
        self.sub += 1;
        self.items.push(Item {
            key,
            body,
            rev: next_rev(),
        });
        self.items.len() - 1
    }

    /// The item at `idx` changed (see [`Item::rev`]).
    fn touch(&mut self, idx: usize) {
        self.items[idx].rev = next_rev();
    }

    pub fn push_notice(&mut self, level: NoticeLevel, text: impl Into<String>) {
        self.push(ItemBody::Notice {
            level,
            text: text.into(),
        });
    }

    fn push_raw(&mut self, record: Value, reason: impl Into<String>) {
        self.push(ItemBody::Raw {
            records: vec![record],
            reason: reason.into(),
        });
    }

    /// Records of an unknown type join the previous item when it holds
    /// unknown records of the same type.
    fn push_unknown(&mut self, record: Value) {
        const REASON: &str = "unknown record type";
        let ty = record.get("type").cloned();
        if let Some(Item {
            body: ItemBody::Raw { records, reason },
            rev,
            ..
        }) = self.items.last_mut()
            && reason == REASON
            && records.last().and_then(|r| r.get("type")).cloned() == ty
        {
            records.push(record);
            *rev = next_rev();
            return;
        }
        self.push_raw(record, REASON);
    }

    /// Rebuilds the transcript from a `get_messages` response. Notices stay.
    pub fn reset_from_messages(&mut self, messages: &[Value]) {
        self.items
            .retain(|i| matches!(i.body, ItemBody::Notice { .. }));
        self.in_flight = None;
        for m in messages {
            let record = Record::from_value(json!({"type": "message_end", "message": m}));
            match &record.kind {
                Kind::MessageEnd(msg) => self.message_end(msg, m),
                _ => self.push_raw(m.clone(), "unparsable message"),
            }
        }
        // Tool calls without a result in the history were interrupted, except
        // those of the last assistant message while a run is still active.
        let live = if self.streaming {
            self.items
                .iter()
                .rev()
                .find(|i| matches!(i.body, ItemBody::Assistant { .. }))
                .map(|i| i.key)
        } else {
            None
        };
        for item in &mut self.items {
            if let ItemBody::Tool(t) = &mut item.body
                && !t.phase.is_finished()
                && (live.is_none() || t.block.map(|b| b.0) != live)
            {
                t.phase = ToolPhase::Interrupted;
                item.rev = next_rev();
            }
        }
    }

    pub fn set_state(&mut self, state: Value) {
        if let Some(s) = state.get("isStreaming").and_then(Value::as_bool) {
            self.streaming = s;
        }
        self.state = Some(state);
    }

    /// The run is over (`agent_settled`, or the session ended): nothing
    /// streams any more and unfinished tools are marked interrupted.
    pub fn settle(&mut self) {
        self.streaming = false;
        self.in_flight = None;
        for item in &mut self.items {
            match &mut item.body {
                ItemBody::Tool(t) if !t.phase.is_finished() => {
                    t.phase = ToolPhase::Interrupted;
                    item.rev = next_rev();
                }
                ItemBody::Assistant { streaming, .. } if *streaming => {
                    *streaming = false;
                    item.rev = next_rev();
                }
                _ => {}
            }
        }
    }

    /// The session is gone: settle, and nothing is queued any more.
    pub fn session_ended(&mut self) {
        self.settle();
        self.queue = Queue::default();
    }

    /// Records that we answered an extension dialog. Returns false when no
    /// such dialog is shown.
    pub fn extension_ui_responded(&mut self, request_id: &str, response: &Value) -> bool {
        let how = if response.get("cancelled").and_then(Value::as_bool) == Some(true) {
            "cancelled".to_owned()
        } else if let Some(c) = response.get("confirmed").and_then(Value::as_bool) {
            format!("confirmed: {c}")
        } else if let Some(v) = response.get("value") {
            format!(
                "answered: {}",
                v.as_str().map_or_else(|| v.to_string(), str::to_owned)
            )
        } else {
            "answered".to_owned()
        };
        for item in self.items.iter_mut().rev() {
            if let ItemBody::ExtensionDialog {
                request_id: id,
                response,
                ..
            } = &mut item.body
                && id == request_id
            {
                *response = Some(how);
                item.rev = next_rev();
                return true;
            }
        }
        false
    }

    fn message_start(&mut self, msg: &Message, raw: &Value) {
        let body = message_body(msg, raw, true);
        let idx = self.push(body);
        self.in_flight = Some(idx);
    }

    fn message_end(&mut self, msg: &Message, raw: &Value) {
        if msg.role == "toolResult"
            && let Some(id) = raw.get("toolCallId").and_then(Value::as_str)
        {
            let tool_name = raw.get("toolName").and_then(Value::as_str).unwrap_or("");
            let result = json!({"content": raw.get("content").cloned().unwrap_or(Value::Null),
                "details": raw.get("details").cloned().unwrap_or(Value::Null)});
            let is_error = raw.get("isError").and_then(Value::as_bool).unwrap_or(false);
            self.drop_in_flight_if_role("toolResult");
            let t = self.tool_mut(id, tool_name, None);
            if t.result.is_none() {
                t.result = Some(result);
                t.is_error = is_error;
            }
            t.phase = ToolPhase::Done;
            return;
        }
        let body = message_body(msg, raw, false);
        let target = match self.in_flight.take() {
            Some(i) if item_role(&self.items[i].body) == Some(msg.role.as_str()) => Some(i),
            // Synced mid-run: the open assistant placeholder is this message.
            _ if msg.role == "assistant" => self.items.iter().rposition(|i| {
                matches!(
                    i.body,
                    ItemBody::Assistant {
                        streaming: true,
                        ..
                    }
                )
            }),
            _ => None,
        };
        let idx = match target {
            Some(i) => {
                self.items[i].body = body;
                self.touch(i);
                i
            }
            None => self.push(body),
        };
        if msg.role == "assistant"
            && let Content::Blocks(blocks) = &msg.content
        {
            let akey = self.items[idx].key;
            for (ci, b) in blocks.iter().enumerate() {
                if let ContentBlock::ToolCall {
                    id,
                    name,
                    arguments,
                } = b
                {
                    let t = self.tool_mut(id, name, Some((akey, ci)));
                    t.tool_call_id = id.clone();
                    t.tool_name = name.clone();
                    t.block = Some((akey, ci));
                    t.args = arguments.clone();
                    if t.phase == ToolPhase::Streaming {
                        t.phase = ToolPhase::Pending;
                    }
                }
            }
        }
    }

    fn drop_in_flight_if_role(&mut self, role: &str) {
        if let Some(i) = self.in_flight
            && item_role(&self.items[i].body) == Some(role)
        {
            self.items.remove(i);
            self.in_flight = None;
        }
    }

    /// The assistant message currently streaming, creating a placeholder if
    /// the run was already streaming when we synced.
    fn streaming_assistant(&mut self) -> usize {
        if let Some(i) = self.in_flight
            && matches!(self.items[i].body, ItemBody::Assistant { .. })
        {
            return i;
        }
        let idx = self.push(ItemBody::Assistant {
            blocks: Vec::new(),
            streaming: true,
            placeholder: true,
            stop_reason: None,
            error: None,
        });
        self.in_flight = Some(idx);
        idx
    }

    fn message_update(&mut self, ev: &AssistantEvent) {
        let idx = self.streaming_assistant();
        self.touch(idx);
        let akey = self.items[idx].key;
        let ItemBody::Assistant { blocks, .. } = &mut self.items[idx].body else {
            unreachable!()
        };
        let Some(ci) = ev.content_index else {
            return; // start / done / error carry no block data
        };
        let delta = ev.delta.as_deref().unwrap_or("");
        let content = ev.content.as_ref().and_then(Value::as_str);
        let ensure = |blocks: &mut Vec<Block>, make: Block| {
            while blocks.len() <= ci {
                blocks.push(Block::Text(String::new()));
            }
            let same = std::mem::discriminant(&blocks[ci]) == std::mem::discriminant(&make);
            if !same {
                blocks[ci] = make;
            }
        };
        let mut tool_change = None;
        match ev.kind.as_str() {
            "text_start" | "text_delta" | "text_end" => {
                ensure(blocks, Block::Text(String::new()));
                if let Block::Text(t) = &mut blocks[ci] {
                    match content {
                        Some(c) if ev.kind == "text_end" => *t = c.to_owned(),
                        _ => t.push_str(delta),
                    }
                }
            }
            "thinking_start" | "thinking_delta" | "thinking_end" => {
                ensure(blocks, Block::Thinking(String::new()));
                if let Block::Thinking(t) = &mut blocks[ci] {
                    match content {
                        Some(c) if ev.kind == "thinking_end" => *t = c.to_owned(),
                        _ => t.push_str(delta),
                    }
                }
            }
            "toolcall_start" | "toolcall_delta" | "toolcall_end" => {
                ensure(
                    blocks,
                    Block::ToolCall {
                        id: String::new(),
                        name: String::new(),
                        arguments: String::new(),
                    },
                );
                if let Block::ToolCall {
                    id,
                    name,
                    arguments,
                } = &mut blocks[ci]
                {
                    if let Some(v) = &ev.id {
                        *id = v.clone();
                    }
                    if let Some(v) = &ev.tool_name {
                        *name = v.clone();
                    }
                    let mut final_args = None;
                    match &ev.tool_call {
                        Some(tc) if ev.kind == "toolcall_end" => {
                            if let ContentBlock::ToolCall {
                                id: i,
                                name: n,
                                arguments: a,
                            } = ContentBlock::from_value(tc.clone())
                            {
                                *id = i;
                                *name = n;
                                *arguments = a.to_string();
                                final_args = Some(a);
                            }
                        }
                        _ => arguments.push_str(delta),
                    }
                    tool_change = Some(ToolBlockChange {
                        block: (akey, ci),
                        id: id.clone(),
                        name: name.clone(),
                        delta: if final_args.is_none() {
                            delta.to_owned()
                        } else {
                            String::new()
                        },
                        final_args,
                    });
                }
            }
            _ => {}
        }
        if let Some(c) = tool_change {
            let t = self.tool_mut(&c.id, &c.name, Some(c.block));
            t.block = Some(c.block);
            if !c.id.is_empty() {
                t.tool_call_id = c.id;
            }
            if !c.name.is_empty() {
                t.tool_name = c.name;
            }
            match c.final_args {
                Some(args) => {
                    t.args = args;
                    if t.phase == ToolPhase::Streaming {
                        t.phase = ToolPhase::Pending;
                    }
                }
                None => t.args_stream.push_str(&c.delta),
            }
        }
    }

    /// The tool item for `id` (or for the tool-call `block`), created when
    /// there is none yet.
    fn tool_mut(
        &mut self,
        id: &str,
        tool_name: &str,
        block: Option<(u64, usize)>,
    ) -> &mut ToolItem {
        let found = self.items.iter().rposition(|i| match &i.body {
            ItemBody::Tool(t) => {
                (!id.is_empty() && t.tool_call_id == id) || (block.is_some() && t.block == block)
            }
            _ => false,
        });
        let idx = match found {
            Some(i) => i,
            None => self.push(ItemBody::Tool(Box::new(ToolItem {
                tool_call_id: id.to_owned(),
                tool_name: tool_name.to_owned(),
                block,
                args_stream: String::new(),
                args: Value::Null,
                phase: ToolPhase::Streaming,
                partial: None,
                result: None,
                is_error: false,
                duration_ms: None,
            }))),
        };
        // Callers change what they get.
        self.touch(idx);
        match &mut self.items[idx].body {
            ItemBody::Tool(t) => t,
            _ => unreachable!(),
        }
    }

    fn tool_event(&mut self, x: &ToolExecution, phase: ExecPhase) {
        let t = self.tool_mut(&x.tool_call_id, x.tool_name.as_deref().unwrap_or(""), None);
        if t.tool_name.is_empty()
            && let Some(n) = &x.tool_name
        {
            t.tool_name = n.clone();
        }
        if let Some(a) = &x.args
            && !a.is_null()
        {
            t.args = a.clone();
        }
        match phase {
            ExecPhase::Start => t.phase = ToolPhase::Running,
            ExecPhase::Update => {
                t.phase = ToolPhase::Running;
                t.partial = x.partial_result.clone();
            }
            ExecPhase::End => {
                t.result = x.result.clone();
                t.is_error = x.is_error.unwrap_or(false);
                t.duration_ms = x.duration_ms;
                t.phase = ToolPhase::Done;
            }
        }
    }

    fn extension_ui(&mut self, req: &ExtensionUiRequest, raw: &Value) {
        let s = |k: &str| req.str(k);
        match req.method.as_str() {
            // Info notifications are transient toasts in pi; only the
            // latest is kept (`extension.toast`). Warnings and errors stay
            // in the transcript.
            "notify" => match s("notifyType") {
                Some("error") => {
                    self.push_notice(NoticeLevel::Error, s("message").unwrap_or_default())
                }
                Some("warning") => {
                    self.push_notice(NoticeLevel::Warning, s("message").unwrap_or_default())
                }
                _ => self.extension.toast = s("message").map(str::to_owned),
            },
            "setStatus" => {
                let key = s("statusKey").unwrap_or("").to_owned();
                match s("statusText") {
                    Some(text) => {
                        self.extension.statuses.insert(key, text.to_owned());
                    }
                    None => {
                        self.extension.statuses.remove(&key);
                    }
                }
            }
            "setWidget" => {
                let key = s("widgetKey").unwrap_or("").to_owned();
                match req.extra.get("widgetLines").and_then(Value::as_array) {
                    Some(lines) => {
                        let lines = lines
                            .iter()
                            .map(|l| l.as_str().map_or_else(|| l.to_string(), str::to_owned))
                            .collect();
                        let below = s("widgetPlacement") == Some("belowEditor");
                        self.extension.widgets.insert(key, Widget { lines, below });
                    }
                    None => {
                        self.extension.widgets.remove(&key);
                    }
                }
            }
            "setTitle" => {
                let title = s("title").unwrap_or_default().to_owned();
                self.push_notice(
                    NoticeLevel::Info,
                    format!("extension set the title: {title}"),
                );
                self.extension.title = Some(title);
            }
            "set_editor_text" => {
                self.push_notice(
                    NoticeLevel::Info,
                    format!(
                        "extension set the editor text: {}",
                        s("text").unwrap_or_default()
                    ),
                );
            }
            _ if req.is_dialog() => {
                self.push(ItemBody::ExtensionDialog {
                    request_id: req.id.clone(),
                    method: req.method.clone(),
                    raw: raw.clone(),
                    response: None,
                });
            }
            _ => self.push_raw(raw.clone(), "unknown extension UI method"),
        }
    }

    fn queue_update(&mut self, q: &QueueUpdate) {
        self.queue = Queue {
            steering: q.steering.clone(),
            follow_up: q.follow_up.clone(),
        };
    }

    /// JSON view of the transcript for UI bindings (`$.current`), with
    /// every optional field.
    pub fn to_value(&self) -> Value {
        self.to_value_with(DataUses::ALL)
    }

    /// [`Self::to_value`] with only the optional fields in `uses`.
    pub fn to_value_with(&self, uses: DataUses) -> Value {
        let mut v = self.to_value_without_items();
        v["items"] = Value::Array(self.items.iter().map(|i| i.to_value_with(uses)).collect());
        v
    }

    /// [`Self::to_value`] with `items` set to `null` (filled by the caller).
    pub fn to_value_without_items(&self) -> Value {
        let ext = &self.extension;
        let statuses: Vec<Value> = ext
            .statuses
            .iter()
            .map(|(k, v)| json!({"key": k, "text": v}))
            .collect();
        let widgets: Vec<Value> = ext
            .widgets
            .iter()
            .map(|(k, w)| {
                json!({"key": k, "lines": w.lines,
                    "placement": if w.below { "belowEditor" } else { "aboveEditor" }})
            })
            .collect();
        let widget_text = |below: bool| {
            ext.widgets
                .values()
                .filter(|w| w.below == below)
                .flat_map(|w| w.lines.iter().map(String::as_str))
                .collect::<Vec<_>>()
                .join("\n")
        };
        let status_text = ext
            .statuses
            .values()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(" · ");
        let above = widget_text(false);
        let below = widget_text(true);
        let lines = |q: &[String]| {
            q.iter()
                .map(|m| one_line(m, 200))
                .collect::<Vec<_>>()
                .join("\n")
        };
        json!({
            "items": Value::Null,
            "streaming": self.streaming,
            "state": self.state.clone().unwrap_or(Value::Null),
            "extension": {
                "statuses": statuses,
                "status_text": status_text,
                "widgets": widgets,
                "widgets_above_text": above,
                "widgets_below_text": below,
                "title": ext.title,
                "toast": ext.toast,
                "visible": !status_text.is_empty() || !above.is_empty(),
            },
            "queue": {
                "steering": self.queue.steering,
                "follow_up": self.queue.follow_up,
                "steering_text": lines(&self.queue.steering),
                "follow_up_text": lines(&self.queue.follow_up),
                "pending": !self.queue.steering.is_empty() || !self.queue.follow_up.is_empty(),
            },
        })
    }
}

enum ExecPhase {
    Start,
    Update,
    End,
}

fn item_role(body: &ItemBody) -> Option<&str> {
    match body {
        ItemBody::User { .. } => Some("user"),
        ItemBody::Assistant { .. } => Some("assistant"),
        ItemBody::Message { role, .. } => Some(role),
        _ => None,
    }
}

fn message_body(msg: &Message, raw: &Value, streaming: bool) -> ItemBody {
    match msg.role.as_str() {
        "user" => ItemBody::User {
            text: msg.content.text(),
        },
        "assistant" => {
            let blocks = match &msg.content {
                Content::Empty => Vec::new(),
                Content::Text(t) => vec![Block::Text(t.clone())],
                Content::Blocks(b) => b
                    .iter()
                    .map(|b| match b {
                        ContentBlock::Text { text } => Block::Text(text.clone()),
                        ContentBlock::Thinking { thinking } => Block::Thinking(thinking.clone()),
                        ContentBlock::ToolCall {
                            id,
                            name,
                            arguments,
                        } => Block::ToolCall {
                            id: id.clone(),
                            name: name.clone(),
                            arguments: arguments.to_string(),
                        },
                        ContentBlock::Image { .. } | ContentBlock::Other(_) => {
                            Block::Other(block_value(b))
                        }
                    })
                    .collect(),
            };
            ItemBody::Assistant {
                blocks,
                streaming,
                placeholder: false,
                stop_reason: msg.stop_reason().map(str::to_owned),
                error: msg.error_message().map(str::to_owned),
            }
        }
        role => ItemBody::Message {
            role: role.to_owned(),
            text: msg.content.text(),
            raw: raw.clone(),
        },
    }
}

fn block_value(b: &ContentBlock) -> Value {
    match b {
        ContentBlock::Image { mime_type } => json!({"type": "image", "mimeType": mime_type}),
        ContentBlock::Other(v) => v.clone(),
        _ => Value::Null,
    }
}

/// Applies one line to the transcript.
pub fn apply(t: &mut Transcript, line: &Line) {
    let record = match line {
        Line::Text(text) => {
            t.push(ItemBody::Text { text: text.clone() });
            return;
        }
        Line::Json(r) => r,
    };
    match &record.kind {
        Kind::Response(r) => {
            if !r.success {
                t.push_notice(
                    NoticeLevel::Error,
                    format!(
                        "{} failed: {}",
                        r.command.as_deref().unwrap_or("command"),
                        r.error.as_deref().unwrap_or("unknown error")
                    ),
                );
            } else if r.command.as_deref() == Some("get_state")
                && let Some(d) = &r.data
            {
                t.set_state(d.clone());
            }
        }
        Kind::AgentStart => t.streaming = true,
        Kind::AgentSettled { aborted } => {
            t.settle();
            if *aborted {
                t.push_notice(NoticeLevel::Info, "aborted");
            }
        }
        Kind::AgentEnd | Kind::TurnStart | Kind::TurnEnd => {}
        Kind::MessageStart(m) => {
            if m.role == "toolResult" {
                return; // shown through its tool item
            }
            t.message_start(m, &record.raw["message"]);
        }
        Kind::MessageUpdate(ev) => t.message_update(ev),
        Kind::MessageEnd(m) => t.message_end(m, &record.raw["message"]),
        Kind::ToolExecutionStart(x) => t.tool_event(x, ExecPhase::Start),
        Kind::ToolExecutionUpdate(x) => t.tool_event(x, ExecPhase::Update),
        Kind::ToolExecutionEnd(x) => t.tool_event(x, ExecPhase::End),
        Kind::ExtensionUiRequest(req) => t.extension_ui(req, &record.raw),
        Kind::QueueUpdate(q) => t.queue_update(q),
        Kind::Unknown => t.push_unknown(record.raw.clone()),
        Kind::Malformed { error } => {
            t.push_raw(record.raw.clone(), format!("could not parse: {error}"))
        }
    }
}

/// The first non-empty line of `s`, trimmed, at most `max` characters
/// (`…` marks a cut or further lines).
pub fn one_line(s: &str, max: usize) -> String {
    let mut lines = s.lines().map(str::trim).filter(|l| !l.is_empty());
    let first = lines.next().unwrap_or("");
    let more = lines.next().is_some();
    let mut out: String = first.chars().take(max).collect();
    if first.chars().count() > max || more {
        out.push('…');
    }
    out
}

/// Bits of an item key that count the items of one key source (see
/// [`Transcript::set_source`]).
const SUB_BITS: u32 = 20;
const SUB_MASK: u64 = (1 << SUB_BITS) - 1;

/// At most `max_lines` lines and about `max_chars` bytes of `s`, with a
/// note on what was left out. A first line longer than `max_chars` is cut
/// (`…`) rather than dropped.
fn cap_lines(s: &str, max_lines: usize, max_chars: usize) -> String {
    let total = s.lines().count();
    let mut out = String::new();
    let mut shown = 0;
    for l in s.lines() {
        if shown == max_lines {
            break;
        }
        if out.len() + l.len() > max_chars {
            if shown == 0 {
                let mut end = max_chars.min(l.len());
                while !l.is_char_boundary(end) {
                    end -= 1;
                }
                out.push_str(&l[..end]);
                out.push('…');
                shown = 1;
            }
            break;
        }
        if shown > 0 {
            out.push('\n');
        }
        out.push_str(l);
        shown += 1;
    }
    if shown < total {
        out.push_str(&format!("\n… ({} more lines)", total - shown));
    }
    out
}

/// A one-line description of a tool call from its arguments.
fn tool_summary(args: &Value, stream: &str) -> String {
    const KEYS: &[&str] = &[
        "command",
        "path",
        "file_path",
        "pattern",
        "query",
        "url",
        "description",
    ];
    let s = match args {
        Value::Object(o) => KEYS
            .iter()
            .find_map(|k| o.get(*k).and_then(Value::as_str))
            .or_else(|| o.values().find_map(Value::as_str))
            .map(str::to_owned)
            .unwrap_or_else(|| args.to_string()),
        Value::Null => stream.to_owned(),
        other => other.to_string(),
    };
    one_line(&s, 120)
}

fn format_duration(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms} ms")
    } else {
        format!("{:.1} s", ms as f64 / 1000.)
    }
}

/// Text of a tool result's `content` blocks.
fn result_content_text(r: &Value) -> String {
    let Some(c) = r.get("content") else {
        return String::new();
    };
    match c {
        Value::String(s) => s.clone(),
        Value::Array(a) => a
            .iter()
            .cloned()
            .map(ContentBlock::from_value)
            .map(|b| match b {
                ContentBlock::Text { text } => text,
                ContentBlock::Image { mime_type } => format!("[image {mime_type}]"),
                other => block_value(&other).to_string(),
            })
            .collect::<Vec<_>>()
            .join("\n"),
        other => other.to_string(),
    }
}

impl ToolItem {
    fn status(&self) -> &'static str {
        match self.phase {
            ToolPhase::Streaming => "streaming",
            ToolPhase::Pending => "pending",
            ToolPhase::Running => "running",
            ToolPhase::Done if self.is_error => "error",
            ToolPhase::Done => "done",
            ToolPhase::Interrupted => "interrupted",
        }
    }

    fn to_value(&self, m: &mut Map<String, Value>, uses: DataUses) {
        let mut put = |k: &str, v: Value| {
            m.insert(k.into(), v);
        };
        let args_text = if self.args.is_null() {
            self.args_stream.clone()
        } else {
            serde_json::to_string_pretty(&self.args).unwrap_or_default()
        };
        let result_text = self
            .result
            .as_ref()
            .or(self.partial.as_ref())
            .map(result_content_text)
            .unwrap_or_default();
        let duration = self.duration_ms.map(format_duration);
        let status = self.status();
        let status_text = match self.phase {
            ToolPhase::Streaming => "preparing…".to_owned(),
            ToolPhase::Pending => "waiting…".to_owned(),
            ToolPhase::Running => "running…".to_owned(),
            ToolPhase::Interrupted => "interrupted".to_owned(),
            ToolPhase::Done => match (&duration, self.is_error) {
                (Some(d), true) => format!("error · {d}"),
                (Some(d), false) => d.clone(),
                (None, true) => "error".to_owned(),
                (None, false) => "done".to_owned(),
            },
        };
        put("kind", json!("tool"));
        put("tool_call_id", json!(self.tool_call_id));
        put("tool_name", json!(self.tool_name));
        if uses.args {
            put("args", self.args.clone());
        }
        put("args_text", json!(cap_lines(&args_text, 200, 20_000)));
        put(
            "summary",
            json!(tool_summary(&self.args, &self.args_stream)),
        );
        put("status", json!(status));
        put("status_text", json!(status_text));
        put("running", json!(!self.phase.is_finished()));
        put("done", json!(self.phase.is_finished()));
        put("interrupted", json!(self.phase == ToolPhase::Interrupted));
        put(
            "succeeded",
            json!(self.phase == ToolPhase::Done && !self.is_error),
        );
        if uses.partial {
            put("partial", self.partial.clone().unwrap_or(Value::Null));
        }
        let images: Vec<&Value> = self
            .result
            .as_ref()
            .and_then(|r| r.get("content"))
            .and_then(Value::as_array)
            .map(|c| c.iter().filter(|b| b["type"] == "image").collect())
            .unwrap_or_default();
        if uses.result {
            put("result", self.result.clone().unwrap_or(Value::Null));
        } else if uses.result_images && !images.is_empty() {
            // Only what an `images` node on `result.content` shows.
            put("result", json!({ "content": images }));
        }
        put("result_text", json!(cap_lines(&result_text, 200, 20_000)));
        put("result_preview", json!(one_line(&result_text, 120)));
        put("is_error", json!(self.is_error));
        put("duration_ms", json!(self.duration_ms));
        put("duration", json!(duration));
        let kind = tool_kind(&self.tool_name);
        put("tool_kind", json!(kind));
        for k in ["shell", "file", "agent", "other"] {
            put(&format!("kind_{k}"), json!(kind == k));
        }
        let diff = edit_diff(&self.args);
        put("has_diff", json!(!diff.is_empty()));
        put("diff_text", json!(cap_lines(&diff, 200, 20_000)));
        put("has_images", json!(!images.is_empty()));
    }
}

/// What a tool does, for coloring its name: `shell` (runs commands),
/// `file` (reads or changes files), `agent` (sessions and subagents) or
/// `other`.
pub fn tool_kind(name: &str) -> &'static str {
    let n = name.to_ascii_lowercase();
    match n.as_str() {
        "bash" | "shell" | "babysit_run" => "shell",
        "read" | "edit" | "write" | "grep" | "find" | "ls" | "glob" => "file",
        _ if n.starts_with("babysit_") || n.contains("agent") || n == "task" => "agent",
        _ => "other",
    }
}

/// An edit call's changes as a diff: `- ` old lines, `+ ` new lines, a
/// blank line between edits. Empty for other calls. Reads `edits:
/// [{oldText, newText}]` or top-level `oldText` / `newText`.
pub fn edit_diff(args: &Value) -> String {
    let pair = |e: &Value| {
        let old = e.get("oldText").or_else(|| e.get("old_string"))?.as_str()?;
        let new = e.get("newText").or_else(|| e.get("new_string"))?.as_str()?;
        Some((old.to_owned(), new.to_owned()))
    };
    let edits: Vec<(String, String)> = match args.get("edits").and_then(Value::as_array) {
        Some(a) => a.iter().filter_map(pair).collect(),
        None => pair(args).into_iter().collect(),
    };
    edits
        .iter()
        .map(|(old, new)| {
            old.lines()
                .map(|l| format!("- {l}"))
                .chain(new.lines().map(|l| format!("+ {l}")))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

impl Item {
    /// JSON view used by UI bindings, with every optional field. `kind`
    /// selects the template.
    pub fn to_value(&self) -> Value {
        self.to_value_with(DataUses::ALL)
    }

    /// [`Self::to_value`] with only the optional fields in `uses`.
    pub fn to_value_with(&self, uses: DataUses) -> Value {
        let mut m = Map::new();
        m.insert("key".into(), json!(self.key));
        let put = |m: &mut Map<String, Value>, k: &str, v: Value| {
            m.insert(k.into(), v);
        };
        match &self.body {
            ItemBody::User { text } => {
                put(&mut m, "kind", json!("user"));
                put(&mut m, "text", json!(text));
            }
            ItemBody::Assistant {
                blocks,
                streaming,
                placeholder,
                stop_reason,
                error,
            } => {
                let text: String = blocks
                    .iter()
                    .filter_map(|b| match b {
                        Block::Text(t) => Some(t.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n\n");
                let thinking: String = blocks
                    .iter()
                    .filter_map(|b| match b {
                        Block::Thinking(t) => Some(t.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n\n");
                let text = text.trim_end().to_owned();
                let thinking = thinking.trim_end().to_owned();
                let has_content =
                    !text.is_empty() || !thinking.is_empty() || error.is_some() || *streaming;
                put(&mut m, "kind", json!("assistant"));
                put(&mut m, "has_content", json!(has_content));
                put(&mut m, "text", json!(text));
                put(&mut m, "thinking", json!(thinking));
                if uses.blocks {
                    put(
                        &mut m,
                        "blocks",
                        Value::Array(blocks.iter().map(Block::to_value).collect()),
                    );
                }
                put(&mut m, "streaming", json!(streaming));
                put(&mut m, "placeholder", json!(placeholder));
                put(&mut m, "stop_reason", json!(stop_reason));
                put(&mut m, "error", json!(error));
            }
            ItemBody::Message { role, text, raw } => {
                put(&mut m, "kind", json!("message"));
                put(&mut m, "role", json!(role));
                put(&mut m, "text", json!(text));
                put(&mut m, "record", raw.clone());
            }
            ItemBody::Tool(t) => t.to_value(&mut m, uses),
            ItemBody::ExtensionDialog {
                request_id,
                method,
                raw,
                response,
            } => {
                let s = |k: &str| raw.get(k).cloned().unwrap_or(Value::Null);
                let options = raw
                    .get("options")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .map(|o| o.as_str().map_or_else(|| o.to_string(), str::to_owned))
                            .collect::<Vec<_>>()
                            .join(" · ")
                    })
                    .unwrap_or_default();
                put(&mut m, "kind", json!("extension_ui"));
                put(&mut m, "request_id", json!(request_id));
                put(&mut m, "method", json!(method));
                put(&mut m, "title", s("title"));
                put(&mut m, "message", s("message"));
                put(&mut m, "options", s("options"));
                put(&mut m, "options_text", json!(options));
                put(&mut m, "input_placeholder", s("placeholder"));
                put(&mut m, "prefill", s("prefill"));
                put(&mut m, "timeout_ms", s("timeout"));
                put(&mut m, "response", json!(response));
                put(&mut m, "pending", json!(response.is_none()));
                put(&mut m, "record", raw.clone());
            }
            ItemBody::Raw { records, reason } => {
                let last = records.last().cloned().unwrap_or(Value::Null);
                put(&mut m, "kind", json!("raw"));
                put(
                    &mut m,
                    "type",
                    last.get("type").cloned().unwrap_or(Value::Null),
                );
                put(&mut m, "reason", json!(reason));
                put(&mut m, "count", json!(records.len()));
                put(&mut m, "grouped", json!(records.len() > 1));
                put(&mut m, "records", json!(records));
                put(&mut m, "record", last);
            }
            ItemBody::Text { text } => {
                put(&mut m, "kind", json!("text"));
                put(&mut m, "text", json!(text));
            }
            ItemBody::Notice { level, text } => {
                put(&mut m, "kind", json!("notice"));
                put(&mut m, "level", json!(level.as_str()));
                put(&mut m, "is_warning", json!(*level == NoticeLevel::Warning));
                put(&mut m, "is_info", json!(*level == NoticeLevel::Info));
                put(&mut m, "is_error", json!(*level == NoticeLevel::Error));
                put(&mut m, "text", json!(text));
            }
        }
        Value::Object(m)
    }
}

impl Block {
    fn to_value(&self) -> Value {
        match self {
            Block::Text(t) => json!({"type": "text", "text": t}),
            Block::Thinking(t) => json!({"type": "thinking", "text": t}),
            Block::ToolCall {
                id,
                name,
                arguments,
            } => json!({"type": "toolCall", "id": id, "name": name, "arguments": arguments}),
            Block::Other(v) => v.clone(),
        }
    }
}

#[cfg(test)]
mod tests;
