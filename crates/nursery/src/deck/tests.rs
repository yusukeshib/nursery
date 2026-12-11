use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context as TaskContext, Poll};

use anyhow::Result;
use futures::io::{AsyncRead, AsyncWrite};
use gpui_kit::{Entity, TestAppContext, VisualTestContext};
use nursery_core::protocol::Line;
use nursery_core::screen::{Screen, parse_screenshot};
use nursery_core::sync::ConnState;
use nursery_core::sync::Update;
use nursery_core::transport::{
    Attachment, LogStream, RunSpec, SessionInfo, SessionRef, SessionState, SessionStatus,
    SharedTransport, Transport, parse_list,
};
use nursery_core::ui::path::{self, Scope};
use nursery_core::ui::{ActionSpec, Node, NodeKind};
use serde_json::{Value, json};

use super::DeckView;

const LIST_FIXTURE: &[u8] =
    include_bytes!("../../../nursery-core/tests/fixtures/babysit-list-all-hosts.json");
const ALL_KINDS: &[u8] =
    include_bytes!("../../../nursery-core/tests/fixtures/babysit-list-all-kinds.json");

#[derive(Default)]
struct Log {
    attaches: Vec<SessionRef>,
    /// `log` calls: session and offset.
    logs: Vec<(SessionRef, u64)>,
    screenshots: Vec<SessionRef>,
    runs: Vec<RunSpec>,
    kills: Vec<SessionRef>,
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
}

fn deck<'a>(
    cx: &'a mut TestAppContext,
    fake: &Fake,
) -> (Entity<DeckView>, &'a mut VisualTestContext) {
    deck_with_state(cx, fake, None)
}

fn deck_with_state<'a>(
    cx: &'a mut TestAppContext,
    fake: &Fake,
    state: Option<std::path::PathBuf>,
) -> (Entity<DeckView>, &'a mut VisualTestContext) {
    cx.update(gpui_kit::init);
    let transport = SharedTransport::new(fake.clone());
    let (view, cx) = cx.add_window_view(|window, cx| {
        DeckView::new(
            crate::definition::builtin(),
            Some(transport),
            state,
            window,
            cx,
        )
    });
    cx.run_until_parked();
    (view, cx)
}

fn action(cx: &mut VisualTestContext, view: &Entity<DeckView>, spec: Value, item: Option<Value>) {
    let spec: ActionSpec = serde_json::from_value(spec).unwrap();
    cx.update(|window, cx| {
        view.update(cx, |v, cx| {
            v.run_action(&spec, None, item.as_ref(), window, cx)
        })
    });
    cx.run_until_parked();
}

fn data(cx: &mut VisualTestContext, view: &Entity<DeckView>) -> Value {
    view.read_with(cx, |v, _| v.data().clone())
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

fn line(v: Value) -> Update {
    Update::Line(Line::parse(v.to_string().as_bytes()))
}

/// Shows every session (all kinds, stopped ones too).
fn show_all(cx: &mut VisualTestContext, view: &Entity<DeckView>) {
    action(
        cx,
        view,
        json!({"name": "set_filter", "field": "kinds", "value": "deck,pi_rpc,process"}),
        None,
    );
    action(
        cx,
        view,
        json!({"name": "set_filter", "field": "running_only", "value": "false"}),
        None,
    );
}

#[gpui_kit::test]
fn polls_sessions_and_hosts(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let (view, cx) = deck(cx, &fake);
    show_all(cx, &view);
    let d = data(cx, &view);
    let rows = sessions(&d);
    assert_eq!(rows.len(), parse_list(LIST_FIXTURE).unwrap().len() + 2);
    assert!(rows.iter().all(|r| r["kind"] == "session"));
    assert!(rows.iter().any(|r| r["host"] == "local"));
    assert!(rows.iter().any(|r| r["host"] == "ts://yusuke-t4-3"));
    assert_eq!(d["hosts"], json!(["local", "ts://h1", "ts://h2"]));
    assert_eq!(d["deck"]["list_loaded"], true);
    assert_eq!(d["session"]["open"], false);
    let items = d["sessions"].as_array().unwrap().len();
    view.read_with(cx, |v, _| {
        assert_eq!(v.list_item_count("sessions"), items);
        assert!(v.driver_session().is_none());
    });
    assert_eq!(fake.log(|l| l.attaches.len()), 0);
}

#[gpui_kit::test]
fn open_switch_and_back_keeps_one_driver(cx: &mut TestAppContext) {
    let fake = Fake::new();
    // Every session is running here, so each open attaches.
    for r in fake.rows.lock().unwrap().iter_mut() {
        r.state = "running".into();
    }
    let (view, cx) = deck(cx, &fake);
    let d = data(cx, &view);
    let rows = sessions(&d).clone();
    let a = rows[0].clone();
    let b = rows[1].clone();
    let a_ref = SessionRef::new(a["host"].as_str().unwrap(), a["id"].as_str().unwrap());
    let b_ref = SessionRef::new(b["host"].as_str().unwrap(), b["id"].as_str().unwrap());

    action(cx, &view, json!("open_session"), Some(a.clone()));
    assert_eq!(fake.open.load(Ordering::SeqCst), 1);
    let d = data(cx, &view);
    assert_eq!(d["session"]["id"], a["id"]);
    assert_eq!(d["session"]["open"], true);
    assert_eq!(row(&d, a_ref.host.as_str(), &a_ref.id)["selected"], true);
    // Sync commands went to A.
    let types: Vec<Value> = fake.log(|l| l.writes.iter().map(|(_, v)| v["type"].clone()).collect());
    assert_eq!(types, [json!("get_state"), json!("get_messages")]);

    // Feed A some output, then switch to B: A's driver ends, B starts with
    // an empty transcript.
    view.update(cx, |v, cx| {
        v.apply_updates(
            vec![Update::Reset {
                messages: vec![json!({"role": "user", "content": "from A"})],
            }],
            cx,
        )
    });
    action(cx, &view, json!("open_session"), Some(b.clone()));
    assert_eq!(
        fake.open.load(Ordering::SeqCst),
        1,
        "the previous attachment must be dropped"
    );
    assert_eq!(
        fake.log(|l| l.attaches.clone()),
        [a_ref.clone(), b_ref.clone()]
    );
    let d = data(cx, &view);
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
    view.read_with(cx, |v, _| assert_eq!(v.driver_session(), Some(&b_ref)));

    // Commands go to B only.
    action(
        cx,
        &view,
        json!({"name": "send_rpc", "rpc": {"type": "get_state"}}),
        None,
    );
    let last = fake.log(|l| l.writes.last().cloned()).unwrap();
    assert_eq!(last.0, b_ref);
    assert_eq!(last.1["type"], "get_state");

    // Opening the open session again is a no-op.
    action(cx, &view, json!("open_session"), Some(b));
    assert_eq!(fake.log(|l| l.attaches.len()), 2);

    // And back to A.
    action(cx, &view, json!("open_session"), Some(a));
    assert_eq!(fake.open.load(Ordering::SeqCst), 1);
    assert_eq!(fake.log(|l| l.attaches.len()), 3);
    view.read_with(cx, |v, _| assert_eq!(v.driver_session(), Some(&a_ref)));

    // Closing the window ends the last driver.
    cx.update(|window, _| window.remove_window());
    cx.run_until_parked();
    drop(view);
    // Entity releases are processed when effects flush.
    let app: &mut TestAppContext = cx;
    app.update(|_| {});
    app.run_until_parked();
    assert_eq!(fake.open.load(Ordering::SeqCst), 0);
}

#[gpui_kit::test]
fn reopening_a_stopped_session_runs_a_new_driver(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let (view, cx) = deck(cx, &fake);
    show_all(cx, &view);
    let d = data(cx, &view);
    let stopped = sessions(&d)
        .iter()
        .find(|r| r["running"] == false)
        .cloned()
        .unwrap();
    action(cx, &view, json!("open_session"), Some(stopped.clone()));
    let d = data(cx, &view);
    assert_eq!(d["session"]["status"], "exited");
    assert_eq!(d["session"]["running"], false);
    assert_eq!(fake.log(|l| (l.statuses, l.attaches.len())), (1, 0));
    // The driver has ended, so opening it again checks its status again.
    action(cx, &view, json!("open_session"), Some(stopped));
    assert_eq!(fake.log(|l| (l.statuses, l.attaches.len())), (2, 0));
}

#[gpui_kit::test]
fn new_session_runs_pi_and_opens_it(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let (view, cx) = deck(cx, &fake);
    action(
        cx,
        &view,
        json!({"name": "new_session", "host": "ts://h2", "cwd": " /srv/work "}),
        None,
    );
    let runs = fake.log(|l| l.runs.clone());
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].host, "ts://h2");
    assert_eq!(runs[0].namespace, "pi-rpc");
    assert_eq!(runs[0].cwd.as_deref(), Some("/srv/work"));
    assert_eq!(runs[0].command, ["pi", "--mode", "rpc"]);
    let new_ref = SessionRef::new("ts://h2", "new1");
    view.read_with(cx, |v, _| assert_eq!(v.driver_session(), Some(&new_ref)));
    let d = data(cx, &view);
    assert_eq!(d["session"]["id"], "new1");
    assert_eq!(d["deck"]["busy"], Value::Null);
    assert_eq!(d["deck"]["notice"]["level"], "info");
    // The list was refreshed and shows the new session, selected.
    assert_eq!(row(&d, "ts://h2", "new1")["selected"], true);

    // The default definition's sheet: opened for a host, cwd from its
    // textarea (empty: the host's default directory); starting closes it.
    action(
        cx,
        &view,
        json!({"name": "begin_new_session", "host": "local"}),
        None,
    );
    assert_eq!(data(cx, &view)["deck"]["new_session"]["host"], "local");
    let form = json!({"name": "new_session", "host": "{{ $.deck.new_session.host }}", "cwd": "{{ $.input.new-cwd }}"});
    action(cx, &view, form, None);
    assert_eq!(data(cx, &view)["deck"]["new_session"], Value::Null);
    let runs = fake.log(|l| l.runs.clone());
    assert_eq!(runs.len(), 2);
    assert_eq!(runs[1].host, "local");
    assert_eq!(runs[1].cwd, None);
    view.read_with(cx, |v, _| {
        assert_eq!(v.driver_session(), Some(&SessionRef::new("local", "new2")))
    });
    assert_eq!(fake.open.load(Ordering::SeqCst), 1);
}

#[gpui_kit::test]
fn stop_session_kills_item_or_open_session(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let (view, cx) = deck(cx, &fake);
    show_all(cx, &view);
    let d = data(cx, &view);
    let running = sessions(&d)
        .iter()
        .find(|r| r["running"] == true)
        .cloned()
        .unwrap();
    let r_ref = SessionRef::new(
        running["host"].as_str().unwrap(),
        running["id"].as_str().unwrap(),
    );

    // No session open and no item: nothing to stop.
    action(cx, &view, json!("stop_session"), None);
    assert!(fake.log(|l| l.kills.is_empty()));
    assert_eq!(data(cx, &view)["deck"]["notice"]["level"], "error");

    // The open session.
    action(cx, &view, json!("open_session"), Some(running.clone()));
    let lists_before = fake.log(|l| l.lists);
    action(cx, &view, json!("stop_session"), None);
    assert_eq!(fake.log(|l| l.kills.clone()), std::slice::from_ref(&r_ref));
    assert!(fake.log(|l| l.lists) > lists_before, "list refreshed");
    let d = data(cx, &view);
    let r = row(&d, &r_ref.host, &r_ref.id);
    assert_eq!(r["state"], "killed");
    assert_eq!(r["running"], false);
    assert_eq!(d["deck"]["notice"]["level"], "info");

    // A row's own session (item scope).
    let other = sessions(&d)
        .iter()
        .find(|r| r["id"] != running["id"])
        .cloned()
        .unwrap();
    action(cx, &view, json!("stop_session"), Some(other.clone()));
    assert_eq!(
        fake.log(|l| l.kills.last().cloned()).unwrap(),
        SessionRef::new(
            other["host"].as_str().unwrap(),
            other["id"].as_str().unwrap()
        )
    );
}

#[gpui_kit::test]
fn feeding_records_updates_the_view_model(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let (view, cx) = deck(cx, &fake);
    action(
        cx,
        &view,
        json!({"name": "open_session", "host": "local", "session": "s1"}),
        None,
    );
    view.update(cx, |v, cx| {
        v.apply_updates(
            vec![
                Update::Reset {
                    messages: vec![json!({"role": "user", "content": "hello"})],
                },
                line(json!({"type": "agent_start"})),
                line(json!({"type": "message_update", "assistantMessageEvent":
                    {"type": "text_delta", "contentIndex": 0, "delta": "Hi "}})),
                line(json!({"type": "message_update", "assistantMessageEvent":
                    {"type": "text_delta", "contentIndex": 0, "delta": "there"}})),
                Update::Offset(123),
            ],
            cx,
        )
    });
    cx.run_until_parked();
    view.read_with(cx, |v, _| {
        let d = v.data();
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
        // The transcript list tracks the item count.
        assert_eq!(
            v.list_item_count("transcript"),
            d["current"]["items"].as_array().unwrap().len()
        );
    });
}

fn find_node<'a>(n: &'a Node, id: &str) -> Option<&'a Node> {
    if n.id == id {
        return Some(n);
    }
    n.children.iter().find_map(|c| find_node(c, id))
}

/// A node of the built-in definition (layout or templates).
fn builtin_node(id: &str) -> Node {
    let def = crate::definition::builtin();
    find_node(&def.layout, id)
        .or_else(|| def.templates.iter().find_map(|t| find_node(&t.layout, id)))
        .cloned()
        .unwrap_or_else(|| panic!("no node {id}"))
}

/// Evaluates a `disabled` condition of the built-in layout against the
/// view's data.
fn disabled(cx: &mut VisualTestContext, view: &Entity<DeckView>, id: &str) -> bool {
    let node = builtin_node(id);
    let cond = match &node.kind {
        NodeKind::Textarea(p) => p.disabled.clone(),
        NodeKind::Button(p) => p.disabled.clone(),
        other => panic!("{id} is {other:?}"),
    }
    .unwrap_or_else(|| panic!("{id} has no disabled condition"));
    let d = data(cx, view);
    path::condition(&cond, Scope::new(&d))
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

fn open_s1(cx: &mut VisualTestContext, view: &Entity<DeckView>) {
    action(
        cx,
        view,
        json!({"name": "open_session", "host": "local", "session": "s1"}),
        None,
    );
}

fn apply(cx: &mut VisualTestContext, view: &Entity<DeckView>, updates: Vec<Update>) {
    view.update(cx, |v, cx| v.apply_updates(updates, cx));
    cx.run_until_parked();
}

fn set_input(cx: &mut VisualTestContext, view: &Entity<DeckView>, text: &str) {
    let state = view.read_with(cx, |v, _| v.inputs["input"].clone());
    cx.update(|window, cx| state.update(cx, |s, cx| s.set_value(text, window, cx)));
}

fn input_text(cx: &mut VisualTestContext, view: &Entity<DeckView>) -> String {
    view.read_with(cx, |v, cx| v.inputs["input"].read(cx).value().to_string())
}

fn submit(cx: &mut VisualTestContext, view: &Entity<DeckView>) {
    cx.update(|window, cx| view.update(cx, |v, cx| v.submit("input", window, cx)));
    cx.run_until_parked();
}

#[gpui_kit::test]
fn cancel_answers_an_extension_dialog(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let (view, cx) = deck(cx, &fake);
    open_s1(cx, &view);
    apply(
        cx,
        &view,
        vec![
            Update::Reset { messages: vec![] },
            line(
                json!({"type": "extension_ui_request", "id": "req-7", "method": "confirm",
                "title": "Clear session?", "message": "All messages will be lost.", "timeout": 60000}),
            ),
        ],
    );
    let d = data(cx, &view);
    let item = d["current"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["kind"] == "extension_ui")
        .cloned()
        .expect("dialog item");
    assert_eq!(item["pending"], true);
    // The default template's Cancel button, run with its item.
    let cancel = builtin_node("ext-cancel");
    let NodeKind::Button(button) = &cancel.kind else {
        panic!("ext-cancel is not a button")
    };
    let cond = button.disabled.clone().unwrap();
    assert!(!path::condition(&cond, Scope::new(&d).with_item(&item)));
    action(
        cx,
        &view,
        serde_json::to_value(&button.action).unwrap(),
        Some(item),
    );
    // Exactly the documented response, with the request's id (not a pd-<n>).
    assert_eq!(
        writes_of(&fake, "extension_ui_response"),
        [json!({"type": "extension_ui_response", "id": "req-7", "cancelled": true})]
    );
    let d = data(cx, &view);
    let item = d["current"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["kind"] == "extension_ui")
        .cloned()
        .unwrap();
    assert_eq!(item["response"], "cancelled");
    assert_eq!(item["pending"], false);
    assert!(path::condition(&cond, Scope::new(&d).with_item(&item)));
}

#[gpui_kit::test]
fn composer_is_disabled_while_not_connected(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let (view, cx) = deck(cx, &fake);
    open_s1(cx, &view);
    // Connecting: the fake attachment never answers get_messages.
    let d = data(cx, &view);
    assert_eq!(d["session"]["status"], "connecting");
    assert_eq!(d["session"]["connected"], false);
    for id in ["input", "send", "steer"] {
        assert!(disabled(cx, &view, id), "{id} enabled while connecting");
    }
    // Enter does nothing and the text stays.
    set_input(cx, &view, "hello");
    submit(cx, &view);
    assert!(writes_of(&fake, "prompt").is_empty());
    assert_eq!(input_text(cx, &view), "hello");

    // Synced: enabled; Enter sends and clears.
    apply(cx, &view, vec![Update::Reset { messages: vec![] }]);
    assert_eq!(data(cx, &view)["session"]["connected"], true);
    for id in ["input", "send"] {
        assert!(!disabled(cx, &view, id), "{id} disabled while live");
    }
    // Abort is shown only while there is a run to abort.
    assert_eq!(data(cx, &view)["session"]["can_abort"], false);
    submit(cx, &view);
    assert_eq!(
        writes_of(&fake, "prompt"),
        [json!({"type": "prompt", "message": "hello", "id": "pd-3"})]
    );
    assert_eq!(input_text(cx, &view), "");
    apply(cx, &view, vec![line(json!({"type": "agent_start"}))]);
    assert_eq!(data(cx, &view)["session"]["can_abort"], true);
    assert!(!disabled(cx, &view, "steer"));

    // Reconnecting: disabled again, with the offset in the status.
    apply(
        cx,
        &view,
        vec![Update::State(ConnState::Reconnecting { offset: 4242 })],
    );
    let d = data(cx, &view);
    assert_eq!(d["session"]["status"], "reconnecting");
    assert_eq!(d["session"]["reconnect_offset"], 4242);
    assert_eq!(d["session"]["status_text"], "reconnecting from offset 4242");
    for id in ["input", "steer"] {
        assert!(disabled(cx, &view, id), "{id} enabled while reconnecting");
    }
    set_input(cx, &view, "later");
    // Even if a disabled button's action runs, the prompt is not sent.
    action(
        cx,
        &view,
        json!({"name": "send_prompt", "input": "input"}),
        None,
    );
    assert_eq!(writes_of(&fake, "prompt").len(), 1);
    assert_eq!(input_text(cx, &view), "later");

    // Live again, then the session exits.
    apply(cx, &view, vec![Update::State(ConnState::Live)]);
    assert!(!disabled(cx, &view, "input"));
    apply(
        cx,
        &view,
        vec![Update::State(ConnState::Exited(SessionStatus {
            state: SessionState::Stopped("killed".into()),
            output_bytes: 0,
            exit_code: Some(143),
        }))],
    );
    let d = data(cx, &view);
    assert_eq!(d["session"]["status"], "exited");
    assert_eq!(d["session"]["exited"], true);
    assert_eq!(d["session"]["running"], false);
    assert_eq!(d["session"]["exit_code"], 143);
    assert_eq!(d["session"]["status_text"], "session killed, exit code 143");
    assert_eq!(d["current"]["streaming"], false);
    assert!(disabled(cx, &view, "input"));

    // A driver error.
    apply(
        cx,
        &view,
        vec![Update::State(ConnState::Error(
            "attach failed: boom".into(),
        ))],
    );
    let d = data(cx, &view);
    assert_eq!(d["session"]["status"], "error");
    assert_eq!(d["session"]["error"], "attach failed: boom");
    assert!(disabled(cx, &view, "input"));
}

#[gpui_kit::test]
fn collapsible_state_is_per_session(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let (view, cx) = deck(cx, &fake);
    open_s1(cx, &view);
    view.update(cx, |v, cx| {
        v.set_expanded(
            "transcript-3-tool".into(),
            true,
            Some(("transcript".into(), 99)),
            cx,
        )
    });
    view.read_with(cx, |v, _| {
        assert_eq!(v.expanded.get("transcript-3-tool"), Some(&true))
    });
    action(
        cx,
        &view,
        json!({"name": "open_session", "host": "local", "session": "s2"}),
        None,
    );
    view.read_with(cx, |v, _| assert!(v.expanded.is_empty()));
}

fn row_by_kind(d: &Value, kind: &str, running: bool) -> Value {
    sessions(d)
        .iter()
        .find(|r| r["session_kind"] == kind && r["running"] == running)
        .cloned()
        .unwrap_or_else(|| panic!("no {kind} row (running: {running})"))
}

fn item_ref(r: &Value) -> SessionRef {
    SessionRef::new(r["host"].as_str().unwrap(), r["id"].as_str().unwrap())
}

#[gpui_kit::test]
fn default_filter_shows_running_pi_rpc_sessions(cx: &mut TestAppContext) {
    let fake = Fake::all_kinds();
    let (view, cx) = deck(cx, &fake);
    let d = data(cx, &view);
    let rows = sessions(&d);
    assert!(!rows.is_empty());
    assert!(
        rows.iter()
            .all(|r| r["running"] == true && r["session_kind"] != "process")
    );
    assert!(rows.iter().any(|r| r["host"] != "local"), "across hosts");
    assert_eq!(d["filter"]["is_default"], true);
    assert_eq!(d["filter"]["total"], parse_list(ALL_KINDS).unwrap().len());
    let items = d["sessions"].as_array().unwrap().len();
    view.read_with(cx, |v, _| assert_eq!(v.list_item_count("sessions"), items));
}

#[gpui_kit::test]
fn read_only_kinds_never_attach_or_write(cx: &mut TestAppContext) {
    let fake = Fake::all_kinds();
    let (view, cx) = deck(cx, &fake);
    show_all(cx, &view);
    let d = data(cx, &view);

    // A pi RPC session that is not ours: read-only transcript from `log`.
    let sub = row_by_kind(&d, "pi_rpc", true);
    action(cx, &view, json!("open_session"), Some(sub.clone()));
    assert_eq!(fake.log(|l| l.logs.clone()), [(item_ref(&sub), 0)]);
    let d = data(cx, &view);
    assert_eq!(d["session"]["kind"], "pi_rpc");
    assert_eq!(d["session"]["read_only"], true);
    assert_eq!(d["session"]["view"], "transcript");
    apply(
        cx,
        &view,
        vec![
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
        ],
    );
    let d = data(cx, &view);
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
    // The composer is hidden and every writing action is refused.
    assert!(disabled(cx, &view, "input"));
    set_input(cx, &view, "hello");
    submit(cx, &view);
    for a in [
        json!({"name": "send_prompt", "input": "input"}),
        json!("abort"),
        json!({"name": "send_rpc", "rpc": {"type": "get_state"}}),
        json!({"name": "send_rpc", "rpc": {"type": "extension_ui_response", "id": "req-1", "cancelled": true}}),
    ] {
        action(cx, &view, a, None);
    }

    // A plain process: Log view from `log`, Screen view from screenshots.
    let proc_row = row_by_kind(&data(cx, &view), "process", true);
    action(cx, &view, json!("open_session"), Some(proc_row.clone()));
    assert_eq!(
        fake.open.load(Ordering::SeqCst),
        1,
        "the previous log stream ended"
    );
    let d = data(cx, &view);
    assert_eq!(d["session"]["kind"], "process");
    assert_eq!(d["session"]["view_log"], true);
    apply(
        cx,
        &view,
        vec![
            Update::Tail {
                start: 0,
                output_bytes: 4,
            },
            Update::LogLine("one".into()),
            Update::LogLine("two".into()),
            Update::Offset(4),
        ],
    );
    let d = data(cx, &view);
    assert_eq!(d["log"]["count"], 2);
    assert_eq!(d["log"]["lines"][1]["text"], "two");
    view.read_with(cx, |v, _| assert_eq!(v.list_item_count("log"), 2));
    action(
        cx,
        &view,
        json!({"name": "set_view", "value": "screen"}),
        None,
    );
    let d = data(cx, &view);
    assert_eq!(d["session"]["view_screen"], true);
    assert_eq!(d["screen"]["loaded"], true);
    assert_eq!(d["screen"]["text"], "ok");
    assert_eq!(fake.log(|l| l.screenshots.len()), 1);
    action(cx, &view, json!({"name": "set_view", "value": "log"}), None);
    view.read_with(cx, |v, _| {
        assert!(v.driver.as_ref().unwrap().screen.is_none())
    });
    // No transcript view for processes.
    action(
        cx,
        &view,
        json!({"name": "set_view", "value": "transcript"}),
        None,
    );
    assert_eq!(data(cx, &view)["session"]["view"], "log");
    action(cx, &view, json!("abort"), None);

    // A session not in the list opens read-only too.
    action(
        cx,
        &view,
        json!({"name": "open_session", "host": "local", "session": "unknown"}),
        None,
    );
    assert_eq!(data(cx, &view)["session"]["kind"], "process");

    // Nothing ever attached or wrote.
    assert_eq!(fake.log(|l| l.attaches.len()), 0);
    assert!(fake.log(|l| l.writes.is_empty()));
    assert_eq!(fake.log(|l| l.logs.len()), 3);
}

#[gpui_kit::test]
fn stop_needs_a_confirming_click_unless_deck(cx: &mut TestAppContext) {
    let fake = Fake::all_kinds();
    let (view, cx) = deck(cx, &fake);
    show_all(cx, &view);
    let d = data(cx, &view);
    let sub = row_by_kind(&d, "pi_rpc", true);
    let sub_ref = item_ref(&sub);
    action(cx, &view, json!("open_session"), Some(sub));

    action(cx, &view, json!("stop_session"), None);
    assert!(fake.log(|l| l.kills.is_empty()), "first click only asks");
    let d = data(cx, &view);
    assert_eq!(d["session"]["stop_pending"], true);
    assert_eq!(d["session"]["stop_label"], "Confirm Stop");
    assert_eq!(d["deck"]["confirm_stop"]["kind"], "pi_rpc");
    // Another action in between cancels it.
    action(
        cx,
        &view,
        json!({"name": "set_filter", "field": "query", "value": ""}),
        None,
    );
    let d = data(cx, &view);
    assert_eq!(d["session"]["stop_pending"], false);
    assert_eq!(d["deck"]["confirm_stop"], Value::Null);
    action(cx, &view, json!("stop_session"), None);
    assert!(fake.log(|l| l.kills.is_empty()));
    // The confirming click kills it.
    action(cx, &view, json!("stop_session"), None);
    assert_eq!(
        fake.log(|l| l.kills.clone()),
        std::slice::from_ref(&sub_ref)
    );
    assert_eq!(data(cx, &view)["session"]["stop_pending"], false);

    // A process row (item scope) also needs two clicks.
    let proc_row = row_by_kind(&data(cx, &view), "process", true);
    action(cx, &view, json!("stop_session"), Some(proc_row.clone()));
    assert_eq!(fake.log(|l| l.kills.len()), 1);
    action(cx, &view, json!("stop_session"), Some(proc_row.clone()));
    assert_eq!(
        fake.log(|l| l.kills.last().cloned()),
        Some(item_ref(&proc_row))
    );

    // A session not in the list needs confirming too.
    action(
        cx,
        &view,
        json!({"name": "stop_session", "host": "local", "session": "unknown"}),
        None,
    );
    assert_eq!(fake.log(|l| l.kills.len()), 2);
}

#[gpui_kit::test]
fn stop_on_a_deck_session_is_immediate(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let (view, cx) = deck(cx, &fake);
    open_s1(cx, &view);
    action(cx, &view, json!("stop_session"), None);
    assert_eq!(
        fake.log(|l| l.kills.clone()),
        [SessionRef::new("local", "s1")]
    );
}

fn scratch_state(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("nursery-test-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir.join("state.json")
}

#[gpui_kit::test]
fn filter_changes_are_persisted(cx: &mut TestAppContext) {
    let path = scratch_state("save");
    let fake = Fake::all_kinds();
    let (view, cx) = deck_with_state(cx, &fake, Some(path.clone()));
    assert!(!path.exists(), "nothing written until the filter changes");
    // Typing into the query textarea runs its `change` action.
    let q = view.read_with(cx, |v, _| v.inputs["filter-query"].clone());
    cx.update(|window, cx| q.update(cx, |s, cx| s.set_value("worker", window, cx)));
    cx.update(|window, cx| view.update(cx, |v, cx| v.input_changed("filter-query", window, cx)));
    action(
        cx,
        &view,
        json!({"name": "toggle_filter", "field": "kinds", "value": "process"}),
        None,
    );
    let d = data(cx, &view);
    assert_eq!(d["filter"]["query"], "worker");
    assert_eq!(d["filter"]["kind_process"], true);
    assert!(
        sessions(&d)
            .iter()
            .all(|r| r["id"].as_str().unwrap().contains("worker"))
    );
    let saved =
        nursery_core::filter::DeckState::parse(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(saved.filter.query, "worker");
    assert!(
        saved
            .filter
            .kinds
            .contains(&nursery_core::sessions::SessionKind::Process)
    );

    // Reset restores the default and the controls show it.
    action(cx, &view, json!("reset_filter"), None);
    assert_eq!(data(cx, &view)["filter"]["is_default"], true);
    assert_eq!(
        view.read_with(cx, |v, cx| v.inputs["filter-query"]
            .read(cx)
            .value()
            .to_string()),
        ""
    );
    let saved =
        nursery_core::filter::DeckState::parse(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(saved, Default::default());
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[gpui_kit::test]
fn saved_filter_is_loaded(cx: &mut TestAppContext) {
    let path = scratch_state("load");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        &path,
        r#"{"filter": {"query": "make", "kinds": ["process"], "running_only": false, "hosts": ["ts://yusuke-t4"]}}"#,
    )
    .unwrap();
    let fake = Fake::all_kinds();
    let (view, cx) = deck_with_state(cx, &fake, Some(path.clone()));
    let d = data(cx, &view);
    assert_eq!(d["filter"]["query"], "make");
    assert_eq!(d["filter"]["host_choice"], "ts://yusuke-t4");
    let rows = sessions(&d);
    assert_eq!(rows.len(), 1, "{rows:#?}");
    assert_eq!(rows[0]["command"], "/bin/zsh -c make test");
    // The controls start from the saved values.
    assert_eq!(
        view.read_with(cx, |v, cx| v.inputs["filter-query"]
            .read(cx)
            .value()
            .to_string()),
        "make"
    );
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[gpui_kit::test]
fn invalid_state_file_falls_back_to_defaults(cx: &mut TestAppContext) {
    let path = scratch_state("invalid");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "{ nope").unwrap();
    let fake = Fake::all_kinds();
    let (view, cx) = deck_with_state(cx, &fake, Some(path.clone()));
    let d = data(cx, &view);
    assert_eq!(d["filter"]["is_default"], true);
    assert_eq!(d["deck"]["notice"]["level"], "error");
    // Not overwritten until the filter changes.
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ nope");
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}
