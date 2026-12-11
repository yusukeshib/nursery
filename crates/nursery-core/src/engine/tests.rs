//! Engine tests against a fake transport (no processes, no GPUI).

use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context as TaskContext, Poll};
use std::time::{Duration, Instant};

use anyhow::Result;
use futures::io::{AsyncRead, AsyncWrite};
use serde_json::{Value, json};

use super::{Action, Engine, EngineHandle, Event, Method, StateFile, patch};
use crate::protocol::Line;
use crate::reducer::NoticeLevel;
use crate::screen::{Screen, parse_screenshot};
use crate::sync::{ConnState, Update};
use crate::transport::{
    Attachment, LogStream, RunSpec, SessionInfo, SessionRef, SessionState, SessionStatus,
    SharedTransport, Transport, parse_list,
};
use crate::ui::action::{self as ui_action, Action as UiAction};
use crate::ui::path::{self, Scope};
use crate::ui::{ActionSpec, Definition, Node, NodeKind};

const LIST_FIXTURE: &[u8] = include_bytes!("../../tests/fixtures/babysit-list-all-hosts.json");
const ALL_KINDS: &[u8] = include_bytes!("../../tests/fixtures/babysit-list-all-kinds.json");

#[derive(Default)]
struct Log {
    attaches: Vec<SessionRef>,
    /// `log` calls: session and offset.
    logs: Vec<(SessionRef, u64)>,
    screenshots: Vec<SessionRef>,
    runs: Vec<RunSpec>,
    kills: Vec<SessionRef>,
    /// `set_title` calls.
    titles: Vec<(SessionRef, Option<String>)>,
    lists: usize,
    statuses: usize,
    /// Commands written to each session, in order.
    writes: Vec<(SessionRef, Value)>,
}

/// A transport without processes. Attachments never produce output; their
/// writes are recorded and `open` counts attachments not yet dropped.
#[derive(Clone)]
struct Fake {
    log: Arc<Mutex<Log>>,
    open: Arc<AtomicUsize>,
    rows: Arc<Mutex<Vec<SessionInfo>>>,
}

impl Fake {
    /// The recorded deck list plus running deck sessions `local/s1` and
    /// `local/s2`.
    fn new() -> Self {
        let mut rows = parse_list(LIST_FIXTURE).unwrap();
        for id in ["s1", "s2"] {
            rows.push(
                SessionInfo::from_value(json!({"id": id, "host": "local", "namespace": "pi-rpc",
                    "state": "running", "started_at": "2020-01-01T00:00:00Z",
                    "cmd": ["pi", "--mode", "rpc"]}))
                .unwrap(),
            );
        }
        Self::with_rows(rows)
    }
    fn with_rows(rows: Vec<SessionInfo>) -> Self {
        Self {
            log: Arc::default(),
            open: Arc::default(),
            rows: Arc::new(Mutex::new(rows)),
        }
    }
    /// Every kind (recorded all-hosts list).
    fn all_kinds() -> Self {
        Self::with_rows(parse_list(ALL_KINDS).unwrap())
    }
    fn log<R>(&self, f: impl FnOnce(&Log) -> R) -> R {
        f(&self.log.lock().unwrap())
    }
    fn open(&self) -> usize {
        self.open.load(Ordering::SeqCst)
    }
}

struct Silent;

impl AsyncRead for Silent {
    fn poll_read(
        self: Pin<&mut Self>,
        _: &mut TaskContext<'_>,
        _: &mut [u8],
    ) -> Poll<std::io::Result<usize>> {
        Poll::Pending
    }
}

struct Recorder {
    session: SessionRef,
    log: Arc<Mutex<Log>>,
    buf: Vec<u8>,
}

impl AsyncWrite for Recorder {
    fn poll_write(
        mut self: Pin<&mut Self>,
        _: &mut TaskContext<'_>,
        data: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        self.buf.extend_from_slice(data);
        while let Some(p) = self.buf.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = self.buf.drain(..=p).collect();
            let v: Value = serde_json::from_slice(&line).unwrap();
            let s = self.session.clone();
            self.log.lock().unwrap().writes.push((s, v));
        }
        Poll::Ready(Ok(data.len()))
    }
    fn poll_flush(self: Pin<&mut Self>, _: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
    fn poll_close(self: Pin<&mut Self>, _: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

struct OpenGuard(Arc<AtomicUsize>);

impl Drop for OpenGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Transport for Fake {
    /// The state of the session's row (running when it has none).
    async fn status(&self, s: &SessionRef) -> Result<SessionStatus> {
        self.log.lock().unwrap().statuses += 1;
        let state = self
            .rows
            .lock()
            .unwrap()
            .iter()
            .find(|r| r.host == s.host && r.id == s.id)
            .map(|r| r.state.clone())
            .unwrap_or_else(|| "running".into());
        Ok(SessionStatus {
            state: if state == "running" {
                SessionState::Running
            } else {
                SessionState::Stopped(state)
            },
            output_bytes: 0,
            exit_code: None,
        })
    }
    fn attach(&self, session: &SessionRef, _since: u64) -> Result<Attachment> {
        self.log.lock().unwrap().attaches.push(session.clone());
        self.open.fetch_add(1, Ordering::SeqCst);
        Ok(Attachment {
            reader: Box::pin(Silent),
            writer: Box::pin(Recorder {
                session: session.clone(),
                log: self.log.clone(),
                buf: Vec::new(),
            }),
            guard: Box::new(OpenGuard(self.open.clone())),
        })
    }
    fn log(&self, session: &SessionRef, since: u64) -> Result<LogStream> {
        self.log.lock().unwrap().logs.push((session.clone(), since));
        self.open.fetch_add(1, Ordering::SeqCst);
        Ok(LogStream {
            reader: Box::pin(Silent),
            guard: Box::new(OpenGuard(self.open.clone())),
        })
    }
    async fn screenshot(&self, session: &SessionRef) -> Result<Screen> {
        self.log.lock().unwrap().screenshots.push(session.clone());
        parse_screenshot(
            br#"{"cols":10,"rows":2,"screen_seq":3,"screen_hash":"h",
                "cells":[{"char":"o","col":0,"row":0},{"char":"k","col":1,"row":0}]}"#,
        )
    }
    async fn list(&self) -> Result<Vec<SessionInfo>> {
        self.log.lock().unwrap().lists += 1;
        Ok(self.rows.lock().unwrap().clone())
    }
    async fn hosts(&self) -> Result<Vec<String>> {
        Ok(vec!["ts://h1".into(), "ts://h2".into()])
    }
    async fn run(&self, spec: &RunSpec) -> Result<SessionRef> {
        self.log.lock().unwrap().runs.push(spec.clone());
        let id = format!("new{}", self.log(|l| l.runs.len()));
        let row = json!({"id": id, "host": spec.host, "namespace": spec.namespace,
            "state": "running", "started_at": "2030-01-01T00:00:00Z", "cmd": spec.command});
        self.rows
            .lock()
            .unwrap()
            .push(SessionInfo::from_value(row).unwrap());
        Ok(SessionRef::new(spec.host.clone(), id))
    }
    async fn kill(&self, session: &SessionRef) -> Result<()> {
        self.log.lock().unwrap().kills.push(session.clone());
        for r in self.rows.lock().unwrap().iter_mut() {
            if r.host == session.host && r.id == session.id {
                r.state = "killed".into();
            }
        }
        Ok(())
    }
    async fn set_title(&self, session: &SessionRef, title: Option<&str>) -> Result<()> {
        self.log
            .lock()
            .unwrap()
            .titles
            .push((session.clone(), title.map(str::to_owned)));
        for r in self.rows.lock().unwrap().iter_mut() {
            if r.host == session.host && r.id == session.id {
                r.title = title.map(str::to_owned);
            }
        }
        Ok(())
    }
}

const TIMEOUT: Duration = Duration::from_secs(10);

/// An engine on a fake transport, its first list loaded.
struct Deck {
    fake: Fake,
    h: EngineHandle,
}

impl Deck {
    fn new(fake: &Fake) -> Self {
        Self::with_state(fake, None)
    }
    fn with_state(fake: &Fake, state: Option<std::path::PathBuf>) -> Self {
        let h = Engine::spawn(
            SharedTransport::new(fake.clone()),
            state.map(StateFile::read_write),
        );
        let d = Self {
            fake: fake.clone(),
            h,
        };
        d.wait_data("the first list and the hosts", |d| {
            d["deck"]["list_loaded"] == true && d["hosts"].as_array().unwrap().len() == 3
        });
        d
    }
    fn act(&self, action: Value) -> Result<Value, String> {
        let action: Action = serde_json::from_value(action).unwrap();
        futures::executor::block_on(self.h.action(action))
    }
    fn data(&self) -> Value {
        let mut d = futures::executor::block_on(self.h.call(Method::State)).unwrap();
        // Bindings see the client's inputs (none here).
        d["input"] = json!({});
        d
    }
    fn wait_data(&self, what: &str, f: impl Fn(&Value) -> bool) -> Value {
        let end = Instant::now() + TIMEOUT;
        loop {
            let d = self.data();
            if f(&d) {
                return d;
            }
            assert!(Instant::now() < end, "timed out waiting for {what}: {d:#}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    fn wait(&self, what: &str, f: impl Fn(&Fake) -> bool) {
        wait_for(what, || f(&self.fake));
    }
    fn inject(&self, updates: Vec<Update>) {
        self.h.with(move |e| e.apply_updates(updates));
    }
    fn driver_session(&self) -> Option<SessionRef> {
        self.h
            .with(|e| e.driver.as_ref().map(|d| d.session.clone()))
    }
    /// Opens `host/id` and waits until its driver is reading.
    fn open(&self, host: &str, id: &str) {
        let before = self.fake.log(|l| l.attaches.len() + l.logs.len());
        self.act(json!({"name": "open_session", "host": host, "id": id}))
            .unwrap();
        self.wait("the driver", |f| {
            f.log(|l| l.attaches.len() + l.logs.len()) > before
        });
        // A deck driver has sent its sync commands.
        if self.data()["session"]["kind"] == "deck" {
            let s = SessionRef::new(host, id);
            self.wait("the sync commands", |f| {
                f.log(|l| l.writes.iter().filter(|(w, _)| *w == s).count() >= 2)
            });
        }
    }
    /// Shows every session (all kinds, stopped ones too).
    fn show_all(&self) {
        self.act(json!({"name": "set_filter", "field": "kinds", "value": "deck,pi_rpc,process"}))
            .unwrap();
        self.act(json!({"name": "set_filter", "field": "running_only", "value": "false"}))
            .unwrap();
    }
}

fn wait_for(what: &str, mut f: impl FnMut() -> bool) {
    let end = Instant::now() + TIMEOUT;
    while !f() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The session items of the sidebar (host items left out).
fn sessions(data: &Value) -> Vec<Value> {
    data["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["kind"] == "session")
        .cloned()
        .collect()
}

fn row(data: &Value, host: &str, id: &str) -> Value {
    sessions(data)
        .iter()
        .find(|r| r["host"] == host && r["id"] == id)
        .cloned()
        .unwrap_or_else(|| panic!("no row {host}/{id}"))
}

fn item_ref(r: &Value) -> SessionRef {
    SessionRef::new(r["host"].as_str().unwrap(), r["id"].as_str().unwrap())
}

/// `{"host", "id"}` arguments of a row.
fn target(name: &str, r: &Value) -> Value {
    json!({"name": name, "host": r["host"], "id": r["id"]})
}

fn line(v: Value) -> Update {
    Update::Line(Line::parse(v.to_string().as_bytes()))
}

fn row_by_kind(d: &Value, kind: &str, running: bool) -> Value {
    sessions(d)
        .iter()
        .find(|r| r["session_kind"] == kind && r["running"] == running)
        .cloned()
        .unwrap_or_else(|| panic!("no {kind} row (running: {running})"))
}

fn writes_of(fake: &Fake, ty: &str) -> Vec<Value> {
    fake.log(|l| {
        l.writes
            .iter()
            .filter(|(_, v)| v["type"] == ty)
            .map(|(_, v)| v.clone())
            .collect()
    })
}

fn builtin() -> Definition {
    crate::ui::check(crate::ui::DEFAULT_DEFINITION)
        .definition
        .expect("valid built-in definition")
}

fn find_node<'a>(n: &'a Node, id: &str) -> Option<&'a Node> {
    if n.id == id {
        return Some(n);
    }
    n.children.iter().find_map(|c| find_node(c, id))
}

/// A node of the built-in definition (layout or templates).
fn builtin_node(id: &str) -> Node {
    let def = builtin();
    find_node(&def.layout, id)
        .or_else(|| def.templates.iter().find_map(|t| find_node(&t.layout, id)))
        .cloned()
        .unwrap_or_else(|| panic!("no node {id}"))
}

/// Evaluates a `disabled` condition of the built-in layout against `data`.
fn disabled(data: &Value, id: &str) -> bool {
    let node = builtin_node(id);
    let cond = match &node.kind {
        NodeKind::Textarea(p) => p.disabled.clone(),
        NodeKind::Button(p) => p.disabled.clone(),
        other => panic!("{id} is {other:?}"),
    }
    .unwrap_or_else(|| panic!("{id} has no disabled condition"));
    path::condition(&cond, Scope::new(data))
}

#[test]
fn polls_sessions_and_hosts() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    deck.show_all();
    let d = deck.data();
    let rows = sessions(&d);
    assert_eq!(rows.len(), parse_list(LIST_FIXTURE).unwrap().len() + 2);
    assert!(rows.iter().all(|r| r["kind"] == "session"));
    assert!(rows.iter().any(|r| r["host"] == "local"));
    assert!(rows.iter().any(|r| r["host"] == "ts://yusuke-t4-3"));
    assert_eq!(d["hosts"], json!(["local", "ts://h1", "ts://h2"]));
    assert_eq!(d["deck"]["list_loaded"], true);
    assert_eq!(d["session"]["open"], false);
    assert!(deck.driver_session().is_none());
    assert_eq!(fake.log(|l| l.attaches.len()), 0);
}

#[test]
fn open_switch_and_back_keeps_one_driver() {
    let fake = Fake::new();
    // Every session is running here, so each open attaches.
    for r in fake.rows.lock().unwrap().iter_mut() {
        r.state = "running".into();
    }
    let deck = Deck::new(&fake);
    let d = deck.data();
    let rows = sessions(&d);
    let a = rows[0].clone();
    let b = rows[1].clone();
    let (a_ref, b_ref) = (item_ref(&a), item_ref(&b));

    deck.open(&a_ref.host, &a_ref.id);
    assert_eq!(fake.open(), 1);
    let d = deck.data();
    assert_eq!(d["session"]["id"], a["id"]);
    assert_eq!(d["session"]["open"], true);
    assert_eq!(row(&d, &a_ref.host, &a_ref.id)["selected"], true);
    // Sync commands went to A.
    let types: Vec<Value> = fake.log(|l| l.writes.iter().map(|(_, v)| v["type"].clone()).collect());
    assert_eq!(types, [json!("get_state"), json!("get_messages")]);

    // Feed A some output, then switch to B: A's driver ends, B starts with
    // an empty transcript.
    deck.inject(vec![Update::Reset {
        messages: vec![json!({"role": "user", "content": "from A"})],
    }]);
    deck.open(&b_ref.host, &b_ref.id);
    assert_eq!(fake.open(), 1, "the previous attachment must be dropped");
    assert_eq!(
        fake.log(|l| l.attaches.clone()),
        [a_ref.clone(), b_ref.clone()]
    );
    let d = deck.data();
    assert_eq!(d["session"]["id"], b["id"]);
    assert_eq!(d["session"]["status"], "connecting");
    // Only B's own "connecting" notice; nothing of A.
    let items = d["current"]["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "{items:?}");
    assert_eq!(items[0]["kind"], "notice");
    assert!(
        items[0]["text"]
            .as_str()
            .unwrap()
            .contains(b_ref.id.as_str())
    );
    assert_eq!(row(&d, &a_ref.host, &a_ref.id)["selected"], false);
    assert_eq!(row(&d, &b_ref.host, &b_ref.id)["selected"], true);
    assert_eq!(deck.driver_session(), Some(b_ref.clone()));

    // Commands go to B only.
    deck.act(json!({"name": "send_rpc", "rpc": {"type": "get_state"}}))
        .unwrap();
    deck.wait("the command", |f| f.log(|l| l.writes.len()) == 5);
    let last = fake.log(|l| l.writes.last().cloned()).unwrap();
    assert_eq!(last.0, b_ref);
    assert_eq!(last.1["type"], "get_state");

    // Opening the open session again is a no-op.
    deck.act(target("open_session", &b)).unwrap();
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(fake.log(|l| l.attaches.len()), 2);

    // And back to A.
    deck.open(&a_ref.host, &a_ref.id);
    assert_eq!(fake.open(), 1);
    assert_eq!(fake.log(|l| l.attaches.len()), 3);
    assert_eq!(deck.driver_session(), Some(a_ref));

    // Dropping the last handle stops the engine and ends the last driver.
    drop(deck);
    wait_for("the last attachment to end", || fake.open() == 0);
}

#[test]
fn reopening_a_stopped_session_runs_a_new_driver() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    deck.show_all();
    let d = deck.data();
    let stopped = sessions(&d)
        .iter()
        .find(|r| r["running"] == false)
        .cloned()
        .unwrap();
    deck.act(target("open_session", &stopped)).unwrap();
    let d = deck.wait_data("exited", |d| d["session"]["status"] == "exited");
    assert_eq!(d["session"]["running"], false);
    assert_eq!(fake.log(|l| (l.statuses, l.attaches.len())), (1, 0));
    // The driver has ended, so opening it again checks its status again.
    deck.act(target("open_session", &stopped)).unwrap();
    deck.wait("a second status", |f| f.log(|l| l.statuses) == 2);
    assert_eq!(fake.log(|l| l.attaches.len()), 0);
}

#[test]
fn new_session_runs_pi_and_opens_it() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    let r = deck
        .act(json!({"name": "new_session", "host": "ts://h2", "cwd": " /srv/work "}))
        .unwrap();
    assert_eq!(r["session"], json!({"host": "ts://h2", "id": "new1"}));
    let runs = fake.log(|l| l.runs.clone());
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].host, "ts://h2");
    assert_eq!(runs[0].namespace, "pi-rpc");
    assert_eq!(runs[0].cwd.as_deref(), Some("/srv/work"));
    assert_eq!(runs[0].command, ["pi", "--mode", "rpc"]);
    assert_eq!(
        deck.driver_session(),
        Some(SessionRef::new("ts://h2", "new1"))
    );
    let d = deck.data();
    assert_eq!(d["session"]["id"], "new1");
    assert_eq!(d["session"]["kind"], "deck");
    assert_eq!(d["deck"]["busy"], Value::Null);
    assert_eq!(d["deck"]["notice"]["level"], "info");
    // The list is refreshed and shows the new session, selected.
    deck.wait_data("the new row", |d| {
        sessions(d)
            .iter()
            .any(|r| r["id"] == "new1" && r["selected"] == true)
    });

    // Without a cwd: the host's default directory.
    deck.act(json!({"name": "new_session", "host": "local"}))
        .unwrap();
    let runs = fake.log(|l| l.runs.clone());
    assert_eq!(runs[1].host, "local");
    assert_eq!(runs[1].cwd, None);
    assert_eq!(
        deck.driver_session(),
        Some(SessionRef::new("local", "new2"))
    );
    deck.wait("one attachment", |f| f.open() == 1);
}

#[test]
fn stop_session_kills_the_named_session() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    deck.show_all();
    let d = deck.data();
    let running = sessions(&d)
        .iter()
        .find(|r| r["running"] == true && r["session_kind"] == "deck")
        .cloned()
        .unwrap();
    let r_ref = item_ref(&running);

    // The open session.
    deck.open(&r_ref.host, &r_ref.id);
    let lists_before = fake.log(|l| l.lists);
    // The reply comes once it is killed.
    deck.act(target("stop_session", &running)).unwrap();
    assert_eq!(fake.log(|l| l.kills.clone()), std::slice::from_ref(&r_ref));
    let d = deck.wait_data("the refreshed list", |d| {
        row(d, &r_ref.host, &r_ref.id)["state"] == "killed"
    });
    assert!(fake.log(|l| l.lists) > lists_before, "list refreshed");
    assert_eq!(row(&d, &r_ref.host, &r_ref.id)["running"], false);
    assert_eq!(d["deck"]["notice"]["level"], "info");
    assert_eq!(d["deck"]["busy"], Value::Null);

    // Another row.
    let other = sessions(&d)
        .iter()
        .find(|r| r["id"] != running["id"] && r["session_kind"] == "deck")
        .cloned()
        .unwrap();
    deck.act(target("stop_session", &other)).unwrap();
    assert_eq!(
        fake.log(|l| l.kills.last().cloned()).unwrap(),
        item_ref(&other)
    );
}

#[test]
fn feeding_records_updates_the_data_model() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    deck.open("local", "s1");
    deck.inject(vec![
        Update::Reset {
            messages: vec![json!({"role": "user", "content": "hello"})],
        },
        line(json!({"type": "agent_start"})),
        line(json!({"type": "message_update", "assistantMessageEvent":
            {"type": "text_delta", "contentIndex": 0, "delta": "Hi "}})),
        line(json!({"type": "message_update", "assistantMessageEvent":
            {"type": "text_delta", "contentIndex": 0, "delta": "there"}})),
        Update::Offset(123),
    ]);
    let d = deck.data();
    assert_eq!(d["session"]["status"], "live");
    assert_eq!(d["session"]["running"], true);
    assert_eq!(d["session"]["offset"], 123);
    assert_eq!(d["current"]["streaming"], true);
    let items: Vec<&Value> = d["current"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| i["kind"] != "notice")
        .collect();
    assert_eq!(items[0]["text"], "hello");
    assert_eq!(items[1]["kind"], "assistant");
    assert_eq!(items[1]["text"], "Hi there");
    assert_eq!(items[1]["placeholder"], true);
}

/// Resolves an action of the built-in definition like the window does and
/// runs it.
fn run_builtin(
    deck: &Deck,
    spec: &ActionSpec,
    data: &Value,
    item: &Value,
) -> Result<Value, String> {
    let scope = Scope::new(data).with_item(item);
    let action = match ui_action::resolve(spec, scope, None).unwrap() {
        UiAction::SendRpc(rpc) => json!({"name": "send_rpc", "rpc": rpc}),
        other => panic!("unexpected {other:?}"),
    };
    deck.act(action)
}

#[test]
fn cancel_answers_an_extension_dialog() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    deck.open("local", "s1");
    deck.inject(vec![
        Update::Reset { messages: vec![] },
        line(
            json!({"type": "extension_ui_request", "id": "req-7", "method": "confirm",
            "title": "Clear session?", "message": "All messages will be lost.", "timeout": 60000}),
        ),
    ]);
    let dialog = |d: &Value| {
        d["current"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["kind"] == "extension_ui")
            .cloned()
            .expect("dialog item")
    };
    let d = deck.data();
    let item = dialog(&d);
    assert_eq!(item["pending"], true);
    // The default template's Cancel button, run with its item.
    let cancel = builtin_node("ext-cancel");
    let NodeKind::Button(button) = &cancel.kind else {
        panic!("ext-cancel is not a button")
    };
    let cond = button.disabled.clone().unwrap();
    assert!(!path::condition(&cond, Scope::new(&d).with_item(&item)));
    run_builtin(&deck, &button.action, &d, &item).unwrap();
    // Exactly the documented response, with the request's id (not a pd-<n>).
    deck.wait("the response", |f| {
        !writes_of(f, "extension_ui_response").is_empty()
    });
    assert_eq!(
        writes_of(&fake, "extension_ui_response"),
        [json!({"type": "extension_ui_response", "id": "req-7", "cancelled": true})]
    );
    let d = deck.data();
    let item = dialog(&d);
    assert_eq!(item["response"], "cancelled");
    assert_eq!(item["pending"], false);
    assert!(path::condition(&cond, Scope::new(&d).with_item(&item)));
}

#[test]
fn prompts_are_sent_only_while_connected() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    deck.open("local", "s1");
    // Connecting: the fake attachment never answers get_messages.
    let d = deck.data();
    assert_eq!(d["session"]["status"], "connecting");
    assert_eq!(d["session"]["connected"], false);
    for id in ["input", "send", "steer"] {
        assert!(disabled(&d, id), "{id} enabled while connecting");
    }
    let e = deck
        .act(json!({"name": "send_prompt", "text": "hello"}))
        .unwrap_err();
    assert_eq!(e, "not connected (connecting…): prompt not sent");
    assert!(writes_of(&fake, "prompt").is_empty());

    // Synced: enabled, and sent.
    deck.inject(vec![Update::Reset { messages: vec![] }]);
    let d = deck.data();
    assert_eq!(d["session"]["connected"], true);
    for id in ["input", "send"] {
        assert!(!disabled(&d, id), "{id} disabled while live");
    }
    // Abort is shown only while there is a run to abort.
    assert_eq!(d["session"]["can_abort"], false);
    // An empty prompt is not sent.
    assert!(
        deck.act(json!({"name": "send_prompt", "text": " \n"}))
            .is_err()
    );
    deck.act(json!({"name": "send_prompt", "text": "hello"}))
        .unwrap();
    deck.wait("the prompt", |f| !writes_of(f, "prompt").is_empty());
    assert_eq!(
        writes_of(&fake, "prompt"),
        [json!({"type": "prompt", "message": "hello", "id": "pd-3"})]
    );
    // The first prompt names the untitled session, and the label follows.
    deck.wait("the title", |f| !f.log(|l| l.titles.is_empty()));
    assert_eq!(
        fake.log(|l| l.titles.clone()),
        [(SessionRef::new("local", "s1"), Some("hello".to_owned()))]
    );
    deck.wait_data("the label", |d| d["session"]["label"] == "hello");
    assert_eq!(deck.data()["session"]["title"], "hello");
    deck.inject(vec![line(json!({"type": "agent_start"}))]);
    let d = deck.data();
    assert_eq!(d["session"]["can_abort"], true);
    assert!(!disabled(&d, "steer"));
    // While streaming a prompt steers.
    deck.act(json!({"name": "send_prompt", "text": "faster"}))
        .unwrap();
    deck.wait("the steer", |f| writes_of(f, "prompt").len() == 2);
    assert_eq!(writes_of(&fake, "prompt")[1]["streamingBehavior"], "steer");
    // Only the first prompt names it.
    assert_eq!(fake.log(|l| l.titles.len()), 1);

    // Reconnecting: disabled again, with the offset in the status.
    deck.inject(vec![Update::State(ConnState::Reconnecting {
        offset: 4242,
    })]);
    let d = deck.data();
    assert_eq!(d["session"]["status"], "reconnecting");
    assert_eq!(d["session"]["reconnect_offset"], 4242);
    assert_eq!(d["session"]["status_text"], "reconnecting from offset 4242");
    for id in ["input", "steer"] {
        assert!(disabled(&d, id), "{id} enabled while reconnecting");
    }
    assert!(
        deck.act(json!({"name": "send_prompt", "text": "later"}))
            .is_err()
    );
    std::thread::sleep(Duration::from_millis(20));
    assert_eq!(writes_of(&fake, "prompt").len(), 2);

    // Live again, then the session exits.
    deck.inject(vec![Update::State(ConnState::Live)]);
    assert!(!disabled(&deck.data(), "input"));
    deck.inject(vec![Update::State(ConnState::Exited(SessionStatus {
        state: SessionState::Stopped("killed".into()),
        output_bytes: 0,
        exit_code: Some(143),
    }))]);
    let d = deck.data();
    assert_eq!(d["session"]["status"], "exited");
    assert_eq!(d["session"]["exited"], true);
    assert_eq!(d["session"]["running"], false);
    assert_eq!(d["session"]["exit_code"], 143);
    assert_eq!(d["session"]["status_text"], "session killed, exit code 143");
    assert_eq!(d["current"]["streaming"], false);
    assert!(disabled(&d, "input"));

    // A driver error.
    deck.inject(vec![Update::State(ConnState::Error(
        "attach failed: boom".into(),
    ))]);
    let d = deck.data();
    assert_eq!(d["session"]["status"], "error");
    assert_eq!(d["session"]["error"], "attach failed: boom");
    assert!(disabled(&d, "input"));
}

#[test]
fn default_filter_shows_running_pi_rpc_sessions() {
    let fake = Fake::all_kinds();
    let deck = Deck::new(&fake);
    let d = deck.data();
    let rows = sessions(&d);
    assert!(!rows.is_empty());
    assert!(
        rows.iter()
            .all(|r| r["running"] == true && r["session_kind"] != "process")
    );
    assert!(rows.iter().any(|r| r["host"] != "local"), "across hosts");
    assert_eq!(d["filter"]["is_default"], true);
    assert_eq!(d["filter"]["total"], parse_list(ALL_KINDS).unwrap().len());
}

#[test]
fn read_only_kinds_never_attach_or_write() {
    let fake = Fake::all_kinds();
    let deck = Deck::new(&fake);
    deck.show_all();
    let d = deck.data();

    // A pi RPC session that is not ours: read-only transcript from `log`.
    let sub = row_by_kind(&d, "pi_rpc", true);
    deck.open(sub["host"].as_str().unwrap(), sub["id"].as_str().unwrap());
    assert_eq!(fake.log(|l| l.logs.clone()), [(item_ref(&sub), 0)]);
    let d = deck.data();
    assert_eq!(d["session"]["kind"], "pi_rpc");
    assert_eq!(d["session"]["read_only"], true);
    assert_eq!(d["session"]["view"], "transcript");
    deck.inject(vec![
        Update::Tail {
            start: 0,
            output_bytes: 10,
        },
        line(json!({"type": "agent_start"})),
        line(json!({"type": "message_update", "assistantMessageEvent":
            {"type": "text_delta", "contentIndex": 0, "delta": "working"}})),
        line(
            json!({"type": "extension_ui_request", "id": "req-1", "method": "confirm", "title": "ok?"}),
        ),
        Update::Offset(10),
    ]);
    let d = deck.data();
    assert_eq!(d["session"]["live"], true);
    assert_eq!(
        d["session"]["connected"], false,
        "never connected for writing"
    );
    assert_eq!(d["session"]["can_abort"], false);
    assert!(
        d["current"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["text"] == "working")
    );
    // The composer is disabled and every writing action is refused.
    assert!(disabled(&d, "input"));
    for a in [
        json!({"name": "send_prompt", "text": "hello"}),
        json!({"name": "abort"}),
        json!({"name": "send_rpc", "rpc": {"type": "get_state"}}),
        json!({"name": "send_rpc", "rpc": {"type": "extension_ui_response", "id": "req-1", "cancelled": true}}),
    ] {
        let e = deck.act(a.clone()).unwrap_err();
        assert!(e.starts_with("read-only session"), "{a}: {e}");
    }

    // A plain process: Log view from `log`, Screen view from screenshots.
    let proc_row = row_by_kind(&deck.data(), "process", true);
    deck.open(
        proc_row["host"].as_str().unwrap(),
        proc_row["id"].as_str().unwrap(),
    );
    assert_eq!(fake.open(), 1, "the previous log stream ended");
    let d = deck.data();
    assert_eq!(d["session"]["kind"], "process");
    assert_eq!(d["session"]["view_log"], true);
    deck.inject(vec![
        Update::Tail {
            start: 0,
            output_bytes: 4,
        },
        Update::LogLine("one".into()),
        Update::LogLine("two".into()),
        Update::Offset(4),
    ]);
    let d = deck.data();
    assert_eq!(d["log"]["count"], 2);
    assert_eq!(d["log"]["lines"][1]["text"], "two");
    deck.act(json!({"name": "set_view", "view": "screen"}))
        .unwrap();
    let d = deck.wait_data("the screen", |d| d["screen"]["loaded"] == true);
    assert_eq!(d["session"]["view_screen"], true);
    assert_eq!(d["screen"]["text"], "ok");
    assert_eq!(fake.log(|l| l.screenshots.len()), 1);
    deck.act(json!({"name": "set_view", "view": "log"}))
        .unwrap();
    assert!(deck.h.with(|e| e.driver.as_ref().unwrap().screen.is_none()));
    // No transcript view for processes.
    assert!(
        deck.act(json!({"name": "set_view", "view": "transcript"}))
            .is_err()
    );
    assert_eq!(deck.data()["session"]["view"], "log");
    assert!(deck.act(json!({"name": "abort"})).is_err());

    // A session not in the list opens read-only too.
    deck.open("local", "unknown");
    assert_eq!(deck.data()["session"]["kind"], "process");

    // Nothing ever attached or wrote.
    assert_eq!(fake.log(|l| l.attaches.len()), 0);
    assert!(fake.log(|l| l.writes.is_empty()));
    assert_eq!(fake.log(|l| l.logs.len()), 3);
}

#[test]
fn backlog_lists_stay_empty_until_caught_up() {
    let fake = Fake::all_kinds();
    let deck = Deck::new(&fake);
    deck.show_all();
    let sub = row_by_kind(&deck.data(), "pi_rpc", true);
    deck.open(sub["host"].as_str().unwrap(), sub["id"].as_str().unwrap());
    deck.inject(vec![
        Update::Tail {
            start: 100,
            output_bytes: 300,
        },
        Update::Notice {
            level: NoticeLevel::Info,
            text: "early".into(),
        },
        Update::Offset(200),
    ]);
    let d = deck.data();
    assert_eq!(d["session"]["status"], "loading");
    assert_eq!(d["session"]["status_text"], "loading history… 50%");
    assert_eq!(d["current"]["items"], json!([]));
    deck.inject(vec![Update::Offset(300)]);
    let d = deck.data();
    assert_eq!(d["session"]["status"], "live");
    // Caught up: the transcript, after a row for the earlier output.
    let items = d["current"]["items"].as_array().unwrap();
    assert_eq!(
        items[0],
        json!({"key": "earlier", "kind": "earlier", "loading": false})
    );
    assert!(items.len() > 1);
    assert_eq!(d["current"]["prepended"], 0);
}

#[test]
fn stop_needs_a_confirming_call_unless_deck() {
    let fake = Fake::all_kinds();
    let deck = Deck::new(&fake);
    deck.show_all();
    let d = deck.data();
    let sub = row_by_kind(&d, "pi_rpc", true);
    let sub_ref = item_ref(&sub);
    deck.open(&sub_ref.host, &sub_ref.id);

    let r = deck.act(target("stop_session", &sub)).unwrap();
    assert_eq!(r["confirm"], true);
    assert!(fake.log(|l| l.kills.is_empty()), "the first call only asks");
    let d = deck.data();
    assert_eq!(d["session"]["stop_pending"], true);
    assert_eq!(d["session"]["stop_label"], "Confirm Stop");
    assert_eq!(d["deck"]["confirm_stop"]["kind"], "pi_rpc");
    assert_eq!(d["deck"]["notice"]["level"], "error");
    // Another action in between cancels it.
    deck.act(json!({"name": "set_filter", "field": "query", "value": ""}))
        .unwrap();
    let d = deck.data();
    assert_eq!(d["session"]["stop_pending"], false);
    assert_eq!(d["deck"]["confirm_stop"], Value::Null);
    assert_eq!(d["deck"]["notice"], Value::Null);
    deck.act(target("stop_session", &sub)).unwrap();
    assert!(fake.log(|l| l.kills.is_empty()));
    // The confirming call kills it.
    deck.act(target("stop_session", &sub)).unwrap();
    assert_eq!(
        fake.log(|l| l.kills.clone()),
        std::slice::from_ref(&sub_ref)
    );
    assert_eq!(deck.data()["session"]["stop_pending"], false);

    // A process row also needs two calls, and a Stop of another session
    // does not confirm it.
    let proc_row = row_by_kind(&deck.data(), "process", true);
    assert_eq!(proc_row["can_stop"], true);
    assert_eq!(proc_row["stop_pending"], false);
    deck.act(target("stop_session", &proc_row)).unwrap();
    assert_eq!(fake.log(|l| l.kills.len()), 1);
    // The sidebar row asks for the confirmation, not the open session's
    // header.
    let d = deck.data();
    let pending = sessions(&d)
        .iter()
        .find(|r| r["key"] == proc_row["key"])
        .cloned()
        .unwrap();
    assert_eq!(pending["stop_pending"], true);
    assert_eq!(pending["can_stop"], false);
    assert_eq!(d["session"]["stop_pending"], false);
    deck.act(json!({"name": "stop_session", "host": "local", "id": "unknown"}))
        .unwrap();
    deck.act(target("stop_session", &proc_row)).unwrap();
    assert_eq!(fake.log(|l| l.kills.len()), 1);
    deck.act(target("stop_session", &proc_row)).unwrap();
    assert_eq!(
        fake.log(|l| l.kills.last().cloned()),
        Some(item_ref(&proc_row))
    );

    // A session not in the list needs confirming too.
    deck.act(json!({"name": "stop_session", "host": "local", "id": "unknown"}))
        .unwrap();
    assert_eq!(fake.log(|l| l.kills.len()), 2);
}

#[test]
fn stop_on_a_deck_session_is_immediate() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    deck.open("local", "s1");
    deck.act(json!({"name": "stop_session", "host": "local", "id": "s1"}))
        .unwrap();
    assert_eq!(
        fake.log(|l| l.kills.clone()),
        [SessionRef::new("local", "s1")]
    );
}

#[test]
fn open_waits_for_the_first_list() {
    let fake = Fake::new();
    let h = Engine::spawn(SharedTransport::new(fake.clone()), None);
    // Sent at once: opened with its kind from the list (deck: attached).
    futures::executor::block_on(h.action(Action::OpenSession {
        host: "local".into(),
        id: "s1".into(),
    }))
    .unwrap();
    wait_for("the attach", || {
        fake.log(|l| l.attaches.clone()) == [SessionRef::new("local", "s1")]
    });
    assert!(fake.log(|l| l.logs.is_empty()));
}

fn scratch_state(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("nursery-engine-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir.join("state.json")
}

#[test]
fn filter_changes_are_persisted() {
    let path = scratch_state("save");
    let fake = Fake::all_kinds();
    let deck = Deck::with_state(&fake, Some(path.clone()));
    assert!(!path.exists(), "nothing written until the filter changes");
    deck.act(json!({"name": "set_filter", "field": "query", "value": "worker"}))
        .unwrap();
    deck.act(json!({"name": "toggle_filter", "field": "kinds", "value": "process"}))
        .unwrap();
    deck.act(json!({"name": "toggle_host", "host": "ts://yusuke-t4"}))
        .unwrap();
    let d = deck.data();
    assert_eq!(d["filter"]["query"], "worker");
    assert_eq!(d["filter"]["kind_process"], true);
    assert!(
        sessions(&d)
            .iter()
            .all(|r| r["id"].as_str().unwrap().contains("worker"))
    );
    let saved = crate::filter::DeckState::parse(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(saved.filter.query, "worker");
    assert!(
        saved
            .filter
            .kinds
            .contains(&crate::sessions::SessionKind::Process)
    );
    assert_eq!(saved.collapsed_hosts, ["ts://yusuke-t4"]);

    // Unknown fields are errors (shown as a notice).
    let e = deck
        .act(json!({"name": "set_filter", "field": "color", "value": "red"}))
        .unwrap_err();
    assert_eq!(deck.data()["deck"]["notice"]["text"], e);

    deck.act(json!({"name": "reset_filter"})).unwrap();
    assert_eq!(deck.data()["filter"]["is_default"], true);
    let saved = crate::filter::DeckState::parse(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(saved.filter, Default::default());
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn saved_filter_is_loaded() {
    let path = scratch_state("load");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        &path,
        r#"{"filter": {"query": "make", "kinds": ["process"], "running_only": false, "hosts": ["ts://yusuke-t4"]}}"#,
    )
    .unwrap();
    let fake = Fake::all_kinds();
    let deck = Deck::with_state(&fake, Some(path.clone()));
    let d = deck.data();
    assert_eq!(d["filter"]["query"], "make");
    assert_eq!(d["filter"]["host_choice"], "ts://yusuke-t4");
    let rows = sessions(&d);
    assert_eq!(rows.len(), 1, "{rows:#?}");
    assert_eq!(rows[0]["command"], "/bin/zsh -c make test");
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn last_session_is_saved_and_restored() {
    let path = scratch_state("restore");
    let fake = Fake::new();
    let deck = Deck::with_state(&fake, Some(path.clone()));
    deck.open("local", "s1");
    let saved = crate::filter::DeckState::parse(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(
        saved.last_session,
        Some(crate::filter::SavedSession {
            host: "local".into(),
            id: "s1".into()
        })
    );
    drop(deck);

    // The next start reopens it.
    let deck = Deck::with_state(&fake, Some(path.clone()));
    deck.act(json!({"name": "restore_session"})).unwrap();
    let d = deck.data();
    assert_eq!(d["session"]["open"], true);
    assert_eq!(d["session"]["id"], "s1");
    drop(deck);

    // A read-only state file (`ui render --live`) is loaded, never written.
    let before = std::fs::read_to_string(&path).unwrap();
    let h = Engine::spawn(
        SharedTransport::new(fake.clone()),
        Some(StateFile::read_only(path.clone())),
    );
    futures::executor::block_on(h.call(Method::Action(Action::OpenSession {
        host: "local".into(),
        id: "s2".into(),
    })))
    .unwrap();
    // Wait until it has opened (after the first list), when the app would
    // save it.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let d = futures::executor::block_on(h.call(Method::State)).unwrap();
        if d["session"]["id"] == "s2" {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "s2 did not open");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    drop(h);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), before);

    // A session that is gone is not opened.
    std::fs::write(
        &path,
        r#"{"last_session": {"host": "local", "id": "gone"}}"#,
    )
    .unwrap();
    let deck = Deck::with_state(&fake, Some(path.clone()));
    deck.act(json!({"name": "restore_session"})).unwrap();
    assert_eq!(deck.data()["session"]["open"], false);
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn invalid_state_file_falls_back_to_defaults() {
    let path = scratch_state("invalid");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "{ nope").unwrap();
    let fake = Fake::all_kinds();
    let deck = Deck::with_state(&fake, Some(path.clone()));
    let d = deck.data();
    assert_eq!(d["filter"]["is_default"], true);
    assert_eq!(d["deck"]["notice"]["level"], "error");
    // Not overwritten until the filter changes.
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ nope");
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

/// Applies the events of `rx` received so far to `data`; the last revision.
fn drain(
    rx: &mut futures::channel::mpsc::UnboundedReceiver<Event>,
    data: &mut Value,
    rev: &mut u64,
    patches: &mut usize,
) {
    while let Ok(e) = rx.try_recv() {
        match e {
            Event::Snapshot { rev: r, data: d } => {
                *data = d;
                *rev = r;
            }
            Event::Patch { rev: r, ops } => {
                assert_eq!(r, *rev + 1, "revisions follow each other");
                for op in &ops {
                    patch::apply(data, op).unwrap();
                }
                *rev = r;
                *patches += 1;
            }
        }
    }
}

#[test]
fn subscribers_get_a_snapshot_then_coalesced_patches() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    let mut rx = deck.h.subscribe();
    let (mut data, mut rev, mut patches) = (Value::Null, 0, 0);
    wait_for("the snapshot", || {
        drain(&mut rx, &mut data, &mut rev, &mut patches);
        !data.is_null()
    });
    assert_eq!(patches, 0);
    let mut state = deck.data();
    state.as_object_mut().unwrap().remove("input");
    assert_eq!(data, state);

    // An action's reply names the revision that shows it.
    let r = deck
        .act(json!({"name": "toggle_host", "host": "local"}))
        .unwrap();
    let shown = r["rev"].as_u64().unwrap();
    assert!(shown > rev);
    drain(&mut rx, &mut data, &mut rev, &mut patches);
    assert!(rev >= shown, "the patch is sent before the reply");
    assert_eq!(
        data["sessions"][0]["collapsed"], true,
        "{:#}",
        data["sessions"][0]
    );

    // A burst of updates: fewer patches than updates, same end state.
    deck.open("local", "s1");
    deck.inject(vec![Update::Reset { messages: vec![] }]);
    let before = patches;
    for i in 0..200 {
        deck.inject(vec![Update::Notice {
            level: NoticeLevel::Info,
            text: format!("m{i}"),
        }]);
    }
    let mut state = deck.data();
    state.as_object_mut().unwrap().remove("input");
    wait_for("the patches to catch up", || {
        drain(&mut rx, &mut data, &mut rev, &mut patches);
        data == state
    });
    assert!(patches - before < 100, "{} patches", patches - before);
}

const SESSION_FIXTURES: [(&str, &[u8]); 2] = [
    (
        "pi-session",
        include_bytes!("../../tests/fixtures/pi-session.jsonl"),
    ),
    (
        "pi-session-tools",
        include_bytes!("../../tests/fixtures/pi-session-tools.jsonl"),
    ),
];

/// Runs `f` on the engine and publishes. The patch the subscriber `rx`
/// gets equals the diff of the data model rebuilt whole before and after;
/// `client` (the subscriber's copy) follows it.
fn step(
    deck: &Deck,
    rx: &mut futures::channel::mpsc::UnboundedReceiver<Event>,
    client: &mut Value,
    f: impl FnOnce(&mut Engine) + Send + 'static,
) {
    // Patches published before (e.g. by the actions of `deck.open`).
    while let Ok(ev) = rx.try_recv() {
        if let Event::Patch { ops, .. } = ev {
            for op in &ops {
                patch::apply(client, op).unwrap();
            }
        }
    }
    let (before, after) = deck.h.with(move |e| {
        let before = e.data();
        f(e);
        e.mark();
        e.publish();
        assert_eq!(e.published, e.data(), "published data model");
        (before, e.data())
    });
    let expected = patch::diff(&before, &after);
    let mut got = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        match ev {
            Event::Patch { ops, .. } => {
                for op in &ops {
                    patch::apply(client, op).unwrap();
                }
                got.push(ops);
            }
            Event::Snapshot { .. } => panic!("a second snapshot"),
        }
    }
    match &got[..] {
        [] => assert!(expected.is_empty(), "no patch for {expected:#?}"),
        [ops] => assert_eq!(ops, &expected),
        more => panic!("{} patches for one step", more.len()),
    }
    assert_eq!(client, &after);
}

/// Published patches are the full diff's, while recorded sessions stream
/// into a read-only transcript, the fields in use change, earlier output is
/// loaded, and the list and filter change. The transcript rebuilt from the
/// raw lines equals the one built from parsed lines.
#[test]
fn patches_equal_the_full_diff_on_recorded_sessions() {
    use crate::framing::Framer;
    use crate::reducer::{Transcript, apply};
    use crate::ui::DataUses;
    for (name, fixture) in SESSION_FIXTURES {
        let fake = Fake::all_kinds();
        let deck = Deck::new(&fake);
        deck.show_all();
        let mut rx = deck.h.subscribe();
        let mut client = Value::Null;
        let (mut rev, mut n) = (0, 0);
        wait_for("the snapshot", || {
            drain(&mut rx, &mut client, &mut rev, &mut n);
            !client.is_null()
        });
        let sub = row_by_kind(&deck.data(), "pi_rpc", true);
        deck.open(sub["host"].as_str().unwrap(), sub["id"].as_str().unwrap());
        let frames = Framer::new(0).push(fixture);
        let (early, late) = frames.split_at(frames.len() / 2);
        let start = late[0].start;
        // None of the optional fields (the builtin definition reads only
        // `result`, for images).
        futures::executor::block_on(deck.h.call(Method::Uses(DataUses::NONE))).unwrap();
        step(&deck, &mut rx, &mut client, move |e| {
            e.apply_updates(vec![Update::Tail {
                start,
                output_bytes: start,
            }])
        });
        for f in late {
            let bytes = f.bytes.clone();
            step(&deck, &mut rx, &mut client, move |e| {
                e.apply_updates(vec![Update::Frame(bytes)])
            });
        }
        let d = deck.data();
        let items = d["current"]["items"].as_array().unwrap();
        assert_eq!(items[0]["kind"], "earlier", "{name}");
        assert!(items.iter().all(|i| i.get("result").is_none()));
        assert!(sessions(&d).iter().all(|r| r.get("raw").is_none()));
        // The builtin definition's fields, then every field again: every
        // row is built again.
        step(&deck, &mut rx, &mut client, |e| e.uses = builtin().uses);
        step(&deck, &mut rx, &mut client, |e| e.uses = DataUses::ALL);
        let d = deck.data();
        assert!(sessions(&d).iter().all(|r| r.get("raw").is_some()));
        assert!(
            d["current"]["items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|i| i.get("result").is_some_and(|r| !r.is_null())),
            "{name}"
        );
        // Load earlier: rebuilt from the raw lines, as from parsed lines.
        let earlier = early.to_vec();
        step(&deck, &mut rx, &mut client, move |e| {
            e.prepend_history(earlier, 0)
        });
        let mut parsed = Transcript::new();
        for f in &frames {
            apply(&mut parsed, &Line::parse(&f.bytes));
        }
        let all_bytes: Vec<u8> = frames
            .iter()
            .flat_map(|f| f.bytes.iter().copied().chain(*b"\n"))
            .collect();
        assert!(
            deck.h
                .with(move |e| e.transcript == parsed && e.history == all_bytes)
        );
        // Items change in place (settle), the filter and the list change.
        step(&deck, &mut rx, &mut client, |e| e.transcript.settle());
        // The open session's row gets a title; a row Stop waits for its
        // confirmation, then is dropped.
        let open = SessionRef::new(sub["host"].as_str().unwrap(), sub["id"].as_str().unwrap());
        let o = open.clone();
        step(&deck, &mut rx, &mut client, move |e| {
            let mut rows = e.sessions.clone();
            let i = rows
                .iter()
                .position(|r| r.host == o.host && r.id == o.id)
                .unwrap();
            let mut row = (*rows[i]).clone();
            row.title = Some("Renamed".into());
            rows[i] = Arc::new(row);
            e.set_sessions(Ok(rows), true);
        });
        assert_eq!(deck.data()["session"]["label"], "Renamed", "{name}");
        step(&deck, &mut rx, &mut client, move |e| {
            e.pending_stop = Some(open)
        });
        step(&deck, &mut rx, &mut client, |e| e.pending_stop = None);
        step(&deck, &mut rx, &mut client, |e| {
            e.change_filter(|f| f.set("query", "rpc")).unwrap()
        });
        step(&deck, &mut rx, &mut client, |e| {
            let mut rows = e.sessions.clone();
            rows.pop();
            e.set_sessions(Ok(rows), true);
        });
        step(&deck, &mut rx, &mut client, |e| {
            e.collapsed_hosts.push("local".into())
        });
        step(&deck, &mut rx, &mut client, |e| e.uses = DataUses::NONE);
        step(&deck, &mut rx, &mut client, |e| e.close_session());
    }
}

/// A transport with `babysit events`: the test feeds each host's stream,
/// and `babysit hosts` answers once released.
#[derive(Clone, Default)]
struct Events {
    streams: Arc<
        Mutex<std::collections::HashMap<String, futures::channel::mpsc::UnboundedSender<Vec<u8>>>>,
    >,
    hosts_released: Arc<std::sync::atomic::AtomicBool>,
}

impl Events {
    /// Sends a line on `host`'s stream, once it is open.
    fn send(&self, host: &str, line: Value) {
        wait_for(&format!("the stream of {host}"), || {
            self.streams.lock().unwrap().contains_key(host)
        });
        let mut bytes = line.to_string().into_bytes();
        bytes.push(b'\n');
        let _ = self.streams.lock().unwrap()[host].unbounded_send(bytes);
    }
    /// Ends `host`'s stream.
    fn end(&self, host: &str) {
        wait_for(&format!("the stream of {host}"), || {
            self.streams.lock().unwrap().remove(host).is_some()
        });
    }
}

impl Transport for Events {
    async fn status(&self, _: &SessionRef) -> Result<SessionStatus> {
        anyhow::bail!("not here")
    }
    fn attach(&self, _: &SessionRef, _: u64) -> Result<Attachment> {
        anyhow::bail!("not here")
    }
    fn log(&self, _: &SessionRef, _: u64) -> Result<LogStream> {
        anyhow::bail!("not here")
    }
    async fn screenshot(&self, _: &SessionRef) -> Result<Screen> {
        anyhow::bail!("not here")
    }
    fn events(&self, host: &str) -> Result<LogStream> {
        use futures::{StreamExt as _, TryStreamExt as _};
        let (tx, rx) = futures::channel::mpsc::unbounded::<Vec<u8>>();
        self.streams.lock().unwrap().insert(host.to_owned(), tx);
        Ok(LogStream {
            reader: Box::pin(rx.map(Ok::<_, std::io::Error>).into_async_read()),
            guard: Box::new(()),
        })
    }
    async fn list(&self) -> Result<Vec<SessionInfo>> {
        anyhow::bail!("events instead")
    }
    async fn hosts(&self) -> Result<Vec<String>> {
        while !self.hosts_released.load(Ordering::SeqCst) {
            async_io::Timer::after(Duration::from_millis(5)).await;
        }
        Ok(vec!["ts://h1".into(), "ts://h2".into()])
    }
    async fn run(&self, _: &RunSpec) -> Result<SessionRef> {
        anyhow::bail!("not here")
    }
    async fn kill(&self, _: &SessionRef) -> Result<()> {
        anyhow::bail!("not here")
    }
}

/// The local list shows before `babysit hosts` answers; each host's first
/// list shows at once; the list is loaded once every known host reported
/// (a list or an error); later changes are gathered.
#[test]
fn host_lists_show_at_once_and_load_when_every_host_reported() {
    let t = Events::default();
    let h = Engine::spawn(SharedTransport::new(t.clone()), None);
    let data = || futures::executor::block_on(h.call(Method::State)).unwrap();
    let wait = |what: &str, f: &dyn Fn(&Value) -> bool| {
        let end = Instant::now() + TIMEOUT;
        loop {
            let d = data();
            if f(&d) {
                return d;
            }
            assert!(Instant::now() < end, "timed out waiting for {what}: {d:#}");
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    let row = |id: &str, state: &str| {
        json!({"id": id, "namespace": "pi-rpc", "state": state,
            "started_at": "2020-01-01T00:00:00Z", "cmd": ["pi", "--mode", "rpc"]})
    };
    let listed = |d: &Value, id: &str| sessions(d).iter().any(|r| r["id"] == id);

    let sent = Instant::now();
    t.send(
        "local",
        json!({"type": "snapshot", "sessions": [row("a", "running")]}),
    );
    let d = wait("the local list", &|d| listed(d, "a"));
    assert!(
        sent.elapsed() < super::LIST_COALESCE / 2,
        "a host's first list is not held back ({:?})",
        sent.elapsed()
    );
    assert_eq!(
        d["hosts"],
        json!(["local"]),
        "`babysit hosts` has not answered"
    );
    assert_eq!(d["deck"]["list_loaded"], false);

    t.hosts_released.store(true, Ordering::SeqCst);
    t.send(
        "ts://h1",
        json!({"type": "snapshot", "sessions": [row("b", "running")]}),
    );
    let d = wait("the list of h1", &|d| listed(d, "b"));
    assert_eq!(d["deck"]["list_loaded"], false, "h2 has not reported");
    t.end("ts://h2");
    let d = wait("every host", &|d| d["deck"]["list_loaded"] == true);
    assert!(
        d["deck"]["list_error"]
            .as_str()
            .is_some_and(|e| e.contains("event stream ended")),
        "{d:#}"
    );
    assert!(listed(&d, "a") && listed(&d, "b"));

    // A later change is applied after the others it may come with.
    let sent = Instant::now();
    t.send(
        "local",
        json!({"type": "changed", "session": row("a", "exited")}),
    );
    wait("the change", &|d| !listed(d, "a"));
    assert!(sent.elapsed() >= super::LIST_COALESCE / 2);
}
