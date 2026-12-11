//! The engine's control protocol: requests, responses and events. The same
//! JSON is used in-process (through [`super::EngineHandle`]) and, as JSON
//! lines, on the control socket.
//!
//! - Request: `{"id": n, "method": "state"|"subscribe"|"action"|"uses"|
//!   "screenshot", "params": {...}}`.
//! - Response: `{"id": n, "result": ...}` or `{"id": n, "error": {"message"}}`.
//! - Events after `subscribe`: a `snapshot` of the data model, then `patch`es
//!   (see [`super::patch`]).
//!
//! Actions are resolved: every binding of a UI definition (`$.input`,
//! `item`) was evaluated by the client that owns it.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::ui::DataUses;

/// A request to the engine.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "RawRequest", into = "RawRequest")]
pub struct Request {
    pub id: u64,
    pub method: Method,
}

/// What a request asks for.
#[derive(Debug, Clone, PartialEq)]
pub enum Method {
    /// The data model (`$` without the client's `input` and view keys).
    State,
    /// Events: a snapshot, then patches.
    Subscribe,
    /// Run an action. The result is `{"rev": n}`: the revision whose patch
    /// (or snapshot) shows the action's effect.
    Action(Action),
    /// The optional fields of the data model the client's definition reads
    /// (see [`DataUses`]); the others are left out from then on. Until a
    /// client says, every field is there. The result is `{"rev": n}`.
    Uses(DataUses),
    /// An offscreen rendering (served by the window side, not the engine).
    Screenshot(Value),
}

#[derive(Serialize, Deserialize)]
struct RawRequest {
    id: u64,
    method: String,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    params: Value,
}

impl TryFrom<RawRequest> for Request {
    type Error = String;
    fn try_from(r: RawRequest) -> Result<Self, String> {
        let method = match r.method.as_str() {
            "state" => Method::State,
            "subscribe" => Method::Subscribe,
            "action" => Method::Action(
                serde_json::from_value(r.params).map_err(|e| format!("action: {e}"))?,
            ),
            "uses" => {
                Method::Uses(serde_json::from_value(r.params).map_err(|e| format!("uses: {e}"))?)
            }
            "screenshot" => Method::Screenshot(r.params),
            other => return Err(format!("unknown method `{other}`")),
        };
        Ok(Request { id: r.id, method })
    }
}

impl From<Request> for RawRequest {
    fn from(r: Request) -> Self {
        let (method, params) = match r.method {
            Method::State => ("state", Value::Null),
            Method::Subscribe => ("subscribe", Value::Null),
            Method::Action(a) => ("action", serde_json::to_value(a).expect("serializable")),
            Method::Uses(u) => ("uses", serde_json::to_value(u).expect("serializable")),
            Method::Screenshot(p) => ("screenshot", p),
        };
        RawRequest {
            id: r.id,
            method: method.to_owned(),
            params,
        }
    }
}

/// A resolved action.
///
/// Actions on the open session (`send_prompt`, `abort`, `send_rpc`,
/// `set_view`, `load_earlier`) name it with `host` and `id`; the engine
/// refuses them when another session is open (the client's view of the open
/// session can lag behind the engine's).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "name", rename_all = "snake_case")]
pub enum Action {
    /// Open a session with the kind of its list row (read-only unless it is
    /// a deck session). Before the first list arrives, it opens once the
    /// list tells its kind.
    OpenSession {
        host: String,
        id: String,
    },
    /// Set a session's title (`babysit title`); `None` removes it.
    RenameSession {
        host: String,
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
    },
    /// Reopen the session opened last (saved in the state file), once the
    /// list shows it. Nothing happens when it is no longer listed or another
    /// session is opened first.
    RestoreSession,
    /// Start `pi --mode rpc` on `host` (in `cwd`), then open it.
    NewSession {
        host: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
    },
    /// Kill a session. A session that is not a deck session needs a second,
    /// confirming call with no other action in between, at least
    /// [`super::CONFIRM_DELAY`] after the first (an earlier one is the second
    /// click of a double-click and is ignored).
    StopSession {
        host: String,
        id: String,
    },
    /// Send a prompt to the open (deck) session; steers while it streams.
    /// The reply comes once it is written to the session (or failed).
    SendPrompt {
        host: String,
        id: String,
        text: String,
    },
    /// Abort the open session's run.
    Abort {
        host: String,
        id: String,
    },
    /// Send a pi RPC command to the open (deck) session. The reply comes
    /// once it is written (or failed).
    SendRpc {
        host: String,
        id: String,
        rpc: Value,
    },
    /// Set filter `field` to `value`.
    SetFilter {
        field: String,
        value: String,
    },
    /// Toggle filter `field` (or `value` in it).
    ToggleFilter {
        field: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value: Option<String>,
    },
    ResetFilter,
    /// Open or close the sidebar section of `host`.
    ToggleHost {
        host: String,
    },
    /// Switch the open session's view: `transcript`, `log` or `screen`.
    SetView {
        host: String,
        id: String,
        view: String,
    },
    /// Load the output before what a read-only transcript shows.
    LoadEarlier {
        host: String,
        id: String,
    },
}

impl Action {
    /// The session an action on the open session names.
    pub fn open_session_target(&self) -> Option<(&str, &str)> {
        match self {
            Action::SendPrompt { host, id, .. }
            | Action::Abort { host, id }
            | Action::SendRpc { host, id, .. }
            | Action::SetView { host, id, .. }
            | Action::LoadEarlier { host, id } => Some((host, id)),
            _ => None,
        }
    }
}

/// The engine's answer to a request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "RawResponse", into = "RawResponse")]
pub struct Response {
    pub id: u64,
    pub result: Result<Value, String>,
}

#[derive(Serialize, Deserialize)]
struct RawResponse {
    id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<ErrorBody>,
}

#[derive(Serialize, Deserialize)]
struct ErrorBody {
    message: String,
}

impl TryFrom<RawResponse> for Response {
    type Error = String;
    fn try_from(r: RawResponse) -> Result<Self, String> {
        let result = match (r.result, r.error) {
            (_, Some(e)) => Err(e.message),
            (Some(v), None) => Ok(v),
            (None, None) => return Err("response without `result` or `error`".into()),
        };
        Ok(Response { id: r.id, result })
    }
}

impl From<Response> for RawResponse {
    fn from(r: Response) -> Self {
        match r.result {
            Ok(v) => RawResponse {
                id: r.id,
                result: Some(v),
                error: None,
            },
            Err(message) => RawResponse {
                id: r.id,
                result: None,
                error: Some(ErrorBody { message }),
            },
        }
    }
}

/// An event of a subscription.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    /// The whole data model at revision `rev`. Always the first event.
    Snapshot { rev: u64, data: Value },
    /// The changes that make revision `rev` from the one before.
    Patch { rev: u64, ops: Vec<Op> },
}

/// One change of a patch. Paths are JSON pointers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Op {
    /// Replace (or add) the value at `path`.
    Set { path: String, value: Value },
    /// Remove the value at `path`.
    Remove { path: String },
    /// Replace `delete` items of the list at `path` from `start` with
    /// `insert`.
    Splice {
        path: String,
        start: usize,
        delete: usize,
        insert: Vec<Value>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn request(v: Value) -> Result<Request, String> {
        serde_json::from_value(v).map_err(|e| e.to_string())
    }

    fn action(v: Value) -> Action {
        match request(json!({"id": 1, "method": "action", "params": v}))
            .unwrap()
            .method
        {
            Method::Action(a) => a,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn decodes_requests() {
        assert_eq!(
            request(json!({"id": 3, "method": "state"})).unwrap(),
            Request {
                id: 3,
                method: Method::State
            }
        );
        assert_eq!(
            request(json!({"id": 4, "method": "subscribe", "params": {}}))
                .unwrap()
                .method,
            Method::Subscribe
        );
        assert_eq!(
            request(json!({"id": 5, "method": "screenshot", "params": {"width": 800}}))
                .unwrap()
                .method,
            Method::Screenshot(json!({"width": 800}))
        );
        let uses = request(json!({"id": 8, "method": "uses", "params": {"result": false}}))
            .unwrap()
            .method;
        assert_eq!(
            uses,
            Method::Uses(DataUses {
                result: false,
                ..DataUses::ALL
            })
        );
        let back: Request = serde_json::from_value(
            serde_json::to_value(Request {
                id: 8,
                method: uses.clone(),
            })
            .unwrap(),
        )
        .unwrap();
        assert_eq!(back.method, uses);
        assert!(
            request(json!({"id": 6, "method": "teleport"}))
                .unwrap_err()
                .contains("unknown method")
        );
        assert!(request(json!({"method": "state"})).is_err(), "id required");
        assert!(request(json!({"id": 7, "method": "action", "params": {"name": "fly"}})).is_err());
    }

    #[test]
    fn decodes_every_action() {
        let cases = [
            (
                json!({"name": "open_session", "host": "ts://a", "id": "s1"}),
                Action::OpenSession {
                    host: "ts://a".into(),
                    id: "s1".into(),
                },
            ),
            (
                json!({"name": "new_session", "host": "local"}),
                Action::NewSession {
                    host: "local".into(),
                    cwd: None,
                },
            ),
            (
                json!({"name": "new_session", "host": "local", "cwd": "/srv"}),
                Action::NewSession {
                    host: "local".into(),
                    cwd: Some("/srv".into()),
                },
            ),
            (
                json!({"name": "stop_session", "host": "local", "id": "x"}),
                Action::StopSession {
                    host: "local".into(),
                    id: "x".into(),
                },
            ),
            (
                json!({"name": "send_prompt", "host": "local", "id": "x", "text": "hi"}),
                Action::SendPrompt {
                    host: "local".into(),
                    id: "x".into(),
                    text: "hi".into(),
                },
            ),
            (
                json!({"name": "abort", "host": "local", "id": "x"}),
                Action::Abort {
                    host: "local".into(),
                    id: "x".into(),
                },
            ),
            (
                json!({"name": "send_rpc", "host": "local", "id": "x", "rpc": {"type": "get_state"}}),
                Action::SendRpc {
                    host: "local".into(),
                    id: "x".into(),
                    rpc: json!({"type": "get_state"}),
                },
            ),
            (
                json!({"name": "set_filter", "field": "query", "value": "a "}),
                Action::SetFilter {
                    field: "query".into(),
                    value: "a ".into(),
                },
            ),
            (
                json!({"name": "toggle_filter", "field": "running_only"}),
                Action::ToggleFilter {
                    field: "running_only".into(),
                    value: None,
                },
            ),
            (json!({"name": "reset_filter"}), Action::ResetFilter),
            (
                json!({"name": "toggle_host", "host": "ts://h"}),
                Action::ToggleHost {
                    host: "ts://h".into(),
                },
            ),
            (
                json!({"name": "set_view", "host": "local", "id": "x", "view": "screen"}),
                Action::SetView {
                    host: "local".into(),
                    id: "x".into(),
                    view: "screen".into(),
                },
            ),
            (
                json!({"name": "load_earlier", "host": "local", "id": "x"}),
                Action::LoadEarlier {
                    host: "local".into(),
                    id: "x".into(),
                },
            ),
        ];
        for (json, expected) in cases {
            assert_eq!(action(json.clone()), expected, "{json}");
            // And back to the same JSON.
            assert_eq!(serde_json::to_value(&expected).unwrap(), json);
        }
        // Required arguments.
        for bad in [
            json!({"name": "open_session", "host": "local"}),
            json!({"name": "send_prompt"}),
            json!({"name": "set_view"}),
            // The open session's actions name it.
            json!({"name": "abort"}),
            json!({"name": "send_prompt", "text": "hi"}),
            json!({"name": "load_earlier"}),
        ] {
            assert!(
                request(json!({"id": 1, "method": "action", "params": bad})).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn responses_and_events_round_trip() {
        let ok = Response {
            id: 1,
            result: Ok(json!({"rev": 3})),
        };
        let err = Response {
            id: 2,
            result: Err("nope".into()),
        };
        assert_eq!(
            serde_json::to_value(&ok).unwrap(),
            json!({"id": 1, "result": {"rev": 3}})
        );
        assert_eq!(
            serde_json::to_value(&err).unwrap(),
            json!({"id": 2, "error": {"message": "nope"}})
        );
        for r in [ok, err] {
            let back: Response = serde_json::from_value(serde_json::to_value(&r).unwrap()).unwrap();
            assert_eq!(back, r);
        }
        let patch = Event::Patch {
            rev: 2,
            ops: vec![
                Op::Set {
                    path: "/session".into(),
                    value: json!({"open": true}),
                },
                Op::Splice {
                    path: "/sessions".into(),
                    start: 1,
                    delete: 0,
                    insert: vec![json!({"key": "a"})],
                },
            ],
        };
        assert_eq!(
            serde_json::to_value(&patch).unwrap(),
            json!({"event": "patch", "rev": 2, "ops": [
                {"op": "set", "path": "/session", "value": {"open": true}},
                {"op": "splice", "path": "/sessions", "start": 1, "delete": 0, "insert": [{"key": "a"}]},
            ]})
        );
        let snap = Event::Snapshot {
            rev: 0,
            data: json!({}),
        };
        assert_eq!(
            serde_json::to_value(&snap).unwrap(),
            json!({"event": "snapshot", "rev": 0, "data": {}})
        );
    }
}
