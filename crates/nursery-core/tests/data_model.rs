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
//! `deck.rename`). So the schema cannot drift from the engine unnoticed.

use std::collections::{BTreeMap, BTreeSet};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use futures::io::AsyncRead;
use nursery_core::engine::{Action, Engine, EngineHandle, Method};
use nursery_core::screen::{Screen, parse_screenshot};
use nursery_core::tail::TRANSCRIPT_STEP_BYTES;
use nursery_core::transport::{
    Attachment, LogStream, RunSpec, SessionInfo, SessionRef, SessionState, SessionStatus,
    SharedTransport, Transport, parse_list,
};
use nursery_core::ui::data::{Shape, shape};
use serde_json::{Value, json};

const ALL_KINDS: &[u8] = include_bytes!("fixtures/babysit-list-all-kinds.json");
const SESSIONS: [&[u8]; 2] = [
    include_bytes!("fixtures/pi-session.jsonl"),
    include_bytes!("fixtures/pi-session-tools.jsonl"),
];
/// Records of the item kinds the recorded sessions lack: a dialog, a title
/// (a notice), unknown records (raw) and a line that is not JSON (text).
const EXTRA: &str = r#"{"type":"extension_ui_request","id":"d1","method":"select","title":"Pick","options":["a","b"],"timeout":1000}
{"type":"extension_ui_request","id":"d2","method":"setTitle","title":"Recorded"}
{"type":"mystery_record","n":1}
{"type":"mystery_record","n":2}
not a JSON line
"#;

/// The keys of `$` the window sets, not the engine.
const CLIENT_KEYS: [&str; 4] = ["$.input", "$.ui", "$.deck.new_session", "$.deck.rename"];

/// A transport without processes: `log` streams the session's output from
/// `outputs` (then waits when following), everything is running, nothing
/// can be started, and lists are polled (no `babysit events`).
struct Fake {
    rows: Vec<SessionInfo>,
    outputs: BTreeMap<String, Arc<Vec<u8>>>,
}

/// `data` from `pos` on, then nothing while following (the session keeps
/// running), else the end.
struct Output {
    data: Arc<Vec<u8>>,
    pos: usize,
    follow: bool,
}

impl AsyncRead for Output {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<std::io::Result<usize>> {
        let rest = &self.data[self.pos.min(self.data.len())..];
        if rest.is_empty() {
            return if self.follow {
                Poll::Pending
            } else {
                Poll::Ready(Ok(0))
            };
        }
        let n = rest.len().min(buf.len());
        buf[..n].copy_from_slice(&rest[..n]);
        self.pos += n;
        Poll::Ready(Ok(n))
    }
}

impl Fake {
    fn output(&self, s: &SessionRef) -> Arc<Vec<u8>> {
        self.outputs.get(&s.id).cloned().unwrap_or_default()
    }
}

impl Transport for Fake {
    async fn status(&self, s: &SessionRef) -> Result<SessionStatus> {
        Ok(SessionStatus {
            state: SessionState::Running,
            output_bytes: self.output(s).len() as u64,
            exit_code: None,
        })
    }
    fn attach(&self, _: &SessionRef, _: u64) -> Result<Attachment> {
        bail!("no attach here")
    }
    fn log(&self, s: &SessionRef, since: u64, follow: bool) -> Result<LogStream> {
        Ok(LogStream {
            reader: Box::pin(Output {
                data: self.output(s),
                pos: since as usize,
                follow,
            }),
            guard: Box::new(()),
        })
    }
    async fn screenshot(&self, _: &SessionRef) -> Result<Screen> {
        parse_screenshot(
            br#"{"cols":10,"rows":2,"screen_seq":3,"screen_hash":"h",
                "cells":[{"char":"o","col":0,"row":0},{"char":"k","col":1,"row":0}]}"#,
        )
    }
    async fn list(&self, host: &str) -> Result<Vec<SessionInfo>> {
        Ok(self
            .rows
            .iter()
            .filter(|r| r.host == host)
            .cloned()
            .collect())
    }
    async fn hosts(&self) -> Result<Vec<String>> {
        let mut hosts: Vec<String> = self
            .rows
            .iter()
            .map(|r| r.host.clone())
            .filter(|h| h != "local")
            .collect();
        hosts.sort();
        hosts.dedup();
        Ok(hosts)
    }
    async fn run(&self, _: &RunSpec) -> Result<SessionRef> {
        bail!("no new sessions here")
    }
    async fn kill(&self, _: &SessionRef) -> Result<()> {
        Ok(())
    }
}

fn block<T>(f: impl std::future::Future<Output = T>) -> T {
    futures::executor::block_on(f)
}

fn state(h: &EngineHandle) -> Value {
    block(h.call(Method::State)).expect("state")
}

/// Waits until `f` holds for `$`, and returns that `$`.
fn wait(h: &EngineHandle, what: &str, f: impl Fn(&Value) -> bool) -> Value {
    let end = Instant::now() + Duration::from_secs(20);
    loop {
        let d = state(h);
        if f(&d) {
            return d;
        }
        assert!(Instant::now() < end, "timed out waiting for {what}: {d:#}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn act(h: &EngineHandle, action: Action) -> Result<Value, String> {
    block(h.action(action))
}

/// A running session row of `$.sessions` with this kind.
fn running_row(d: &Value, kind: &str) -> SessionRef {
    let row = d["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["kind"] == "session" && r["session_kind"] == kind && r["running"] == true)
        .unwrap_or_else(|| panic!("no running {kind} row in {:#}", d["sessions"]));
    SessionRef::new(row["host"].as_str().unwrap(), row["id"].as_str().unwrap())
}

/// Every `$` of the run described in the module docs.
fn engine_states() -> Vec<Value> {
    let rows = parse_list(ALL_KINDS).unwrap();
    // The pi session's output: the recorded sessions and the extra records,
    // repeated until it is more than a read-only transcript reads at first
    // (so it starts with an `earlier` item).
    let mut once: Vec<u8> = SESSIONS.concat();
    once.extend_from_slice(EXTRA.as_bytes());
    let mut transcript = Vec::new();
    while (transcript.len() as u64) < TRANSCRIPT_STEP_BYTES + once.len() as u64 {
        transcript.extend_from_slice(&once);
    }
    let transcript = Arc::new(transcript);
    let log = Arc::new(b"hello\n\x1b[31mred\x1b[0m line\nlast\n".to_vec());
    let outputs = rows
        .iter()
        .map(|r| {
            let out = match nursery_core::sessions::classify(r) {
                nursery_core::sessions::SessionKind::Process => log.clone(),
                _ => transcript.clone(),
            };
            (r.id.clone(), out)
        })
        .collect();
    let h = Engine::spawn(SharedTransport::new(Fake { rows, outputs }), None);

    let mut states = Vec::new();
    states.push(wait(&h, "the first list", |d| {
        d["deck"]["list_loaded"] == true
    }));
    // Every session, a closed host section.
    for (field, value) in [("kinds", "deck,pi_rpc,process"), ("running_only", "false")] {
        act(
            &h,
            Action::SetFilter {
                field: field.into(),
                value: value.into(),
            },
        )
        .unwrap();
    }
    let d = state(&h);
    let closed = d["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|r| r["kind"] == "host")
        .unwrap()["host"]
        .as_str()
        .unwrap()
        .to_owned();
    act(&h, Action::ToggleHost { host: closed }).unwrap();
    states.push(state(&h));

    // A read-only pi session with earlier output.
    let pi = running_row(&states[1], "pi_rpc");
    act(
        &h,
        Action::OpenSession {
            host: pi.host.clone(),
            id: pi.id.clone(),
        },
    )
    .unwrap();
    states.push(wait(&h, "the transcript", |d| {
        d["session"]["status"] == "live" && d["current"]["items"][0]["kind"] == "earlier"
    }));
    act(
        &h,
        Action::LoadEarlier {
            host: pi.host.clone(),
            id: pi.id.clone(),
        },
    )
    .unwrap();
    states.push(wait(&h, "the earlier output", |d| {
        d["current"]["prepended"].as_u64().is_some_and(|n| n > 0)
    }));
    // A failed action leaves a notice, commands are not sent to it (a
    // notice item), and a Stop waits for its confirmation (with no other
    // action in between).
    let _ = act(
        &h,
        Action::NewSession {
            host: "local".into(),
            cwd: None,
        },
    );
    let _ = act(
        &h,
        Action::SendRpc {
            host: pi.host.clone(),
            id: pi.id.clone(),
            rpc: json!({"type": "get_state"}),
        },
    );
    act(
        &h,
        Action::StopSession {
            host: pi.host.clone(),
            id: pi.id.clone(),
        },
    )
    .unwrap();
    states.push(wait(&h, "the Stop and the notice", |d| {
        d["deck"]["confirm_stop"].is_object() && d["deck"]["notice"].is_object()
    }));

    // A process: Log, then Screen.
    let process = running_row(&states[1], "process");
    act(
        &h,
        Action::OpenSession {
            host: process.host.clone(),
            id: process.id.clone(),
        },
    )
    .unwrap();
    states.push(wait(&h, "the log", |d| {
        d["log"]["count"].as_u64().is_some_and(|n| n > 0)
    }));
    act(
        &h,
        Action::SetView {
            host: process.host,
            id: process.id,
            view: "screen".into(),
        },
    )
    .unwrap();
    states.push(wait(&h, "the screen", |d| d["screen"]["loaded"] == true));
    states
}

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
