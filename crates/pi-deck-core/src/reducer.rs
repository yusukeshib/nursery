//! Pure conversation reducer: `apply(&mut Transcript, Line)`.
//!
//! Nothing that arrives is silently dropped: records without a dedicated
//! item become [`ItemBody::Raw`], non-JSON lines become [`ItemBody::Text`].
//! Records that only change state (run lifecycle, extension status widgets)
//! update [`Transcript`] fields instead of adding items.

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

use crate::protocol::{
    AssistantEvent, Content, ContentBlock, ExtensionUiRequest, Kind, Line, Message, Record,
    ToolExecution,
};

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Transcript {
    pub items: Vec<Item>,
    /// A run is active (between `agent_start` and `agent_settled`).
    pub streaming: bool,
    /// Last `get_state` data.
    pub state: Option<Value>,
    /// Latest extension `setStatus` / `setWidget` / `setTitle` values, by key.
    pub extension_status: BTreeMap<String, Value>,
    /// Index of the message between its `message_start` and `message_end`.
    in_flight: Option<usize>,
    next_key: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    /// Stable per transcript; used as the list key in the UI.
    pub key: u64,
    pub body: ItemBody,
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
    /// Any other message role (system, toolResult without execution events,
    /// bashExecution, custom, ...).
    Message {
        role: String,
        text: String,
        raw: Value,
    },
    ToolExecution {
        tool_call_id: String,
        tool_name: String,
        args: Value,
        partial: Option<Value>,
        result: Option<Value>,
        is_error: bool,
        done: bool,
    },
    Raw {
        record: Value,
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

impl Transcript {
    pub fn new() -> Self {
        Self::default()
    }

    fn push(&mut self, body: ItemBody) -> usize {
        let key = self.next_key;
        self.next_key += 1;
        self.items.push(Item { key, body });
        self.items.len() - 1
    }

    pub fn push_notice(&mut self, level: NoticeLevel, text: impl Into<String>) {
        self.push(ItemBody::Notice {
            level,
            text: text.into(),
        });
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
                _ => {
                    self.push(ItemBody::Raw {
                        record: m.clone(),
                        reason: "unparsable message".into(),
                    });
                }
            }
        }
    }

    pub fn set_state(&mut self, state: Value) {
        if let Some(s) = state.get("isStreaming").and_then(Value::as_bool) {
            self.streaming = s;
        }
        self.state = Some(state);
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
            let tool_name = raw
                .get("toolName")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let result = json!({"content": raw.get("content").cloned().unwrap_or(Value::Null),
                "details": raw.get("details").cloned().unwrap_or(Value::Null)});
            let is_error = raw.get("isError").and_then(Value::as_bool).unwrap_or(false);
            self.drop_in_flight_if_role("toolResult");
            let idx = self.tool_index(id, &tool_name, None);
            if let ItemBody::ToolExecution {
                result: r,
                is_error: e,
                done,
                ..
            } = &mut self.items[idx].body
            {
                *r = Some(result);
                *e = is_error;
                *done = true;
            }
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
        match target {
            Some(i) => self.items[i].body = body,
            None => {
                self.push(body);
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
                            }
                        }
                        _ => arguments.push_str(delta),
                    }
                }
            }
            _ => {}
        }
    }

    fn tool_index(&mut self, id: &str, tool_name: &str, args: Option<&Value>) -> usize {
        if let Some(i) = self.items.iter().rposition(
            |i| matches!(&i.body, ItemBody::ToolExecution { tool_call_id, .. } if tool_call_id == id),
        ) {
            return i;
        }
        self.push(ItemBody::ToolExecution {
            tool_call_id: id.to_owned(),
            tool_name: tool_name.to_owned(),
            args: args.cloned().unwrap_or(Value::Null),
            partial: None,
            result: None,
            is_error: false,
            done: false,
        })
    }

    fn tool_event(&mut self, t: &ToolExecution, phase: ToolPhase) {
        let idx = self.tool_index(
            &t.tool_call_id,
            t.tool_name.as_deref().unwrap_or(""),
            t.args.as_ref(),
        );
        let ItemBody::ToolExecution {
            partial,
            result,
            is_error,
            done,
            ..
        } = &mut self.items[idx].body
        else {
            unreachable!()
        };
        match phase {
            ToolPhase::Start => {}
            ToolPhase::Update => *partial = t.partial_result.clone(),
            ToolPhase::End => {
                *result = t.result.clone();
                *is_error = t.is_error.unwrap_or(false);
                *done = true;
            }
        }
    }

    fn extension_ui(&mut self, req: &ExtensionUiRequest, raw: &Value) {
        let s = |k: &str| req.extra.get(k).and_then(Value::as_str);
        match req.method.as_str() {
            "notify" => {
                let level = match s("notifyType") {
                    Some("error") => NoticeLevel::Error,
                    Some("warning") => NoticeLevel::Warning,
                    _ => NoticeLevel::Info,
                };
                self.push_notice(level, s("message").unwrap_or_default());
            }
            "setStatus" | "setWidget" | "setTitle" => {
                let key = match req.method.as_str() {
                    "setStatus" => format!("status:{}", s("statusKey").unwrap_or("")),
                    "setWidget" => format!("widget:{}", s("widgetKey").unwrap_or("")),
                    _ => "title".to_owned(),
                };
                self.extension_status.insert(key, raw.clone());
            }
            _ => {
                let reason = if req.is_dialog() {
                    "extension dialog (not supported yet)"
                } else {
                    "extension UI request"
                };
                self.push(ItemBody::Raw {
                    record: raw.clone(),
                    reason: reason.into(),
                });
            }
        }
    }

    /// JSON view of the transcript for UI bindings (`$.current`).
    pub fn to_value(&self) -> Value {
        json!({
            "items": self.items.iter().map(Item::to_value).collect::<Vec<_>>(),
            "streaming": self.streaming,
            "state": self.state.clone().unwrap_or(Value::Null),
            "extension_status": Value::Object(
                self.extension_status.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
            ),
        })
    }
}

enum ToolPhase {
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
            t.streaming = false;
            if *aborted {
                t.push_notice(NoticeLevel::Info, "aborted");
            }
        }
        Kind::AgentEnd | Kind::TurnStart | Kind::TurnEnd => {}
        Kind::MessageStart(m) => {
            if m.role == "toolResult" {
                return; // shown through its tool execution item
            }
            t.message_start(m, &record.raw["message"]);
        }
        Kind::MessageUpdate(ev) => t.message_update(ev),
        Kind::MessageEnd(m) => t.message_end(m, &record.raw["message"]),
        Kind::ToolExecutionStart(x) => t.tool_event(x, ToolPhase::Start),
        Kind::ToolExecutionUpdate(x) => t.tool_event(x, ToolPhase::Update),
        Kind::ToolExecutionEnd(x) => t.tool_event(x, ToolPhase::End),
        Kind::ExtensionUiRequest(req) => t.extension_ui(req, &record.raw),
        Kind::Unknown => {
            t.push(ItemBody::Raw {
                record: record.raw.clone(),
                reason: "unknown record type".into(),
            });
        }
        Kind::Malformed { error } => {
            t.push(ItemBody::Raw {
                record: record.raw.clone(),
                reason: format!("could not parse: {error}"),
            });
        }
    }
}

impl Item {
    /// JSON view used by UI bindings. `kind` selects the template.
    pub fn to_value(&self) -> Value {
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
                put(
                    &mut m,
                    "blocks",
                    Value::Array(blocks.iter().map(Block::to_value).collect()),
                );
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
            ItemBody::ToolExecution {
                tool_call_id,
                tool_name,
                args,
                partial,
                result,
                is_error,
                done,
            } => {
                put(&mut m, "kind", json!("tool"));
                put(&mut m, "tool_call_id", json!(tool_call_id));
                put(&mut m, "tool_name", json!(tool_name));
                put(&mut m, "args", args.clone());
                put(&mut m, "partial", partial.clone().unwrap_or(Value::Null));
                put(&mut m, "result", result.clone().unwrap_or(Value::Null));
                let result_text = result
                    .as_ref()
                    .or(partial.as_ref())
                    .and_then(|r| r.get("content"))
                    .map(|c| {
                        Content::Blocks(
                            c.as_array()
                                .cloned()
                                .unwrap_or_default()
                                .into_iter()
                                .map(ContentBlock::from_value)
                                .collect(),
                        )
                        .text()
                    })
                    .unwrap_or_default();
                put(&mut m, "result_text", json!(result_text));
                put(&mut m, "is_error", json!(is_error));
                put(&mut m, "done", json!(done));
            }
            ItemBody::Raw { record, reason } => {
                put(&mut m, "kind", json!("raw"));
                put(
                    &mut m,
                    "type",
                    record.get("type").cloned().unwrap_or(Value::Null),
                );
                put(&mut m, "reason", json!(reason));
                put(&mut m, "record", record.clone());
            }
            ItemBody::Text { text } => {
                put(&mut m, "kind", json!("text"));
                put(&mut m, "text", json!(text));
            }
            ItemBody::Notice { level, text } => {
                put(&mut m, "kind", json!("notice"));
                put(&mut m, "level", json!(level.as_str()));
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
mod tests {
    use super::*;
    use crate::framing::Framer;

    const FIXTURE: &[u8] = include_bytes!("../tests/fixtures/pi-session.jsonl");

    fn fixture_lines() -> Vec<Line> {
        let mut f = Framer::new(0);
        f.push(FIXTURE)
            .into_iter()
            .map(|fr| Line::parse(&fr.bytes))
            .collect()
    }

    fn assistants(t: &Transcript) -> Vec<(String, String)> {
        t.items
            .iter()
            .filter(|i| matches!(i.body, ItemBody::Assistant { .. }))
            .map(|i| {
                let v = i.to_value();
                (
                    v["text"].as_str().unwrap().to_owned(),
                    v["thinking"].as_str().unwrap().to_owned(),
                )
            })
            .collect()
    }

    #[test]
    fn fixture_full_stream() {
        let mut t = Transcript::new();
        for l in fixture_lines() {
            apply(&mut t, &l);
        }
        assert!(!t.streaming);
        let users: Vec<_> = t
            .items
            .iter()
            .filter_map(|i| match &i.body {
                ItemBody::User { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(users.len(), 3);
        assert_eq!(users[0], "say hi in one word");
        let a = assistants(&t);
        assert_eq!(a[0].0, "Hi");
        assert_eq!(a.last().unwrap().0, "No");
        assert!(a.last().unwrap().1.contains("17 times"));
        // The bash prompt produced one tool execution with output.
        let tools: Vec<_> = t
            .items
            .iter()
            .filter(|i| matches!(i.body, ItemBody::ToolExecution { done: true, .. }))
            .collect();
        assert_eq!(tools.len(), 1);
        assert!(
            tools[0].to_value()["result_text"]
                .as_str()
                .unwrap()
                .contains("hi")
        );
        // No streaming assistant left open.
        assert!(t.items.iter().all(|i| !matches!(
            i.body,
            ItemBody::Assistant {
                streaming: true,
                ..
            }
        )));
        assert!(t.state.is_some());
        assert!(t.extension_status.contains_key("widget:process-uptime"));
    }

    #[test]
    fn streaming_text_accumulates_before_end() {
        let mut t = Transcript::new();
        let lines = fixture_lines();
        // Stop right after the thinking deltas, before thinking_end.
        let cut = lines
            .iter()
            .position(|l| matches!(l, Line::Json(r) if r.raw["assistantMessageEvent"]["type"] == "thinking_end"))
            .unwrap();
        for l in &lines[..cut] {
            apply(&mut t, l);
        }
        let last = t
            .items
            .iter()
            .rev()
            .find(|i| matches!(i.body, ItemBody::Assistant { .. }))
            .unwrap();
        let v = last.to_value();
        assert_eq!(v["streaming"], true);
        assert!(
            v["thinking"]
                .as_str()
                .unwrap()
                .starts_with("I'm checking whether 391")
        );
        assert!(t.streaming);
    }

    #[test]
    fn get_messages_snapshot_matches_stream() {
        let lines = fixture_lines();
        let messages = lines
            .iter()
            .find_map(|l| match l {
                Line::Json(r) if r.raw["command"] == "get_messages" => {
                    Some(r.raw["data"]["messages"].as_array().unwrap().clone())
                }
                _ => None,
            })
            .unwrap();
        let mut snap = Transcript::new();
        snap.reset_from_messages(&messages);
        let mut live = Transcript::new();
        for l in &lines {
            apply(&mut live, l);
        }
        assert_eq!(assistants(&snap), assistants(&live));
    }

    #[test]
    fn placeholder_for_in_flight_stream_is_replaced_by_end() {
        let lines = fixture_lines();
        // Start in the middle of the last assistant message (after a few deltas).
        let start = lines
            .iter()
            .position(|l| matches!(l, Line::Json(r) if r.raw["assistantMessageEvent"]["type"] == "thinking_delta"))
            .unwrap()
            + 2;
        let mut t = Transcript::new();
        for l in &lines[start..] {
            apply(&mut t, l);
        }
        let a: Vec<_> = t
            .items
            .iter()
            .filter(|i| matches!(i.body, ItemBody::Assistant { .. }))
            .collect();
        assert_eq!(a.len(), 1);
        let v = a[0].to_value();
        assert_eq!(v["placeholder"], false);
        assert_eq!(v["streaming"], false);
        assert_eq!(v["text"], "No");
        assert!(v["thinking"].as_str().unwrap().starts_with("I'm checking"));
    }

    #[test]
    fn unknown_malformed_and_text_lines_are_shown() {
        let mut t = Transcript::new();
        for raw in [
            &b"{\"type\":\"future_event\",\"x\":1}"[..],
            b"{\"type\":\"message_end\",\"message\":\"oops\"}",
            b"Warning: something on stderr",
        ] {
            apply(&mut t, &Line::parse(raw));
        }
        let kinds: Vec<_> = t
            .items
            .iter()
            .map(|i| i.to_value()["kind"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(kinds, vec!["raw", "raw", "text"]);
    }
}
