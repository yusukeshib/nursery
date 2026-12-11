//! Window tests: the view side of the engine (list states, resolving
//! actions, the composer, the sheet, collapsibles, filter controls). The
//! engine's behavior is tested in `nursery_core::engine`.

use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context as TaskContext, Poll};
use std::time::{Duration, Instant};

use anyhow::Result;
use futures::Stream;
use futures::channel::mpsc;
use futures::io::{AsyncRead, AsyncWrite};
use gpui_kit::{App, Entity, TestAppContext, VisualTestContext};
use nursery_core::engine::Engine;
use nursery_core::screen::Screen;
use nursery_core::transport::{
    Attachment, LogStream, RunSpec, SessionInfo, SessionRef, SessionState, SessionStatus,
    SharedTransport, Transport, parse_list,
};
use nursery_core::ui::ActionSpec;
use serde_json::{Value, json};

use super::DeckView;

const ALL_KINDS: &[u8] =
    include_bytes!("../../../nursery-core/tests/fixtures/babysit-list-all-kinds.json");

#[derive(Default)]
struct Log {
    runs: Vec<RunSpec>,
    kills: Vec<SessionRef>,
    titles: Vec<(SessionRef, Option<String>)>,
    writes: Vec<Value>,
}

/// A transport without processes. A deck session's attachment answers
/// `get_messages` when told to ([`Fake::sync`]).
#[derive(Clone)]
struct Fake {
    log: Arc<Mutex<Log>>,
    rows: Arc<Mutex<Vec<SessionInfo>>>,
    output: Arc<Mutex<Option<mpsc::UnboundedSender<Vec<u8>>>>>,
}

impl Fake {
    fn new() -> Self {
        let mut rows = parse_list(ALL_KINDS).unwrap();
        for id in ["s1", "s2"] {
            rows.push(
                SessionInfo::from_value(json!({"id": id, "host": "local", "namespace": "pi-rpc",
                    "state": "running", "started_at": "2020-01-01T00:00:00Z",
                    "cmd": ["pi", "--mode", "rpc"]}))
                .unwrap(),
            );
        }
        Self {
            log: Arc::default(),
            rows: Arc::new(Mutex::new(rows)),
            output: Arc::default(),
        }
    }
    fn log<R>(&self, f: impl FnOnce(&Log) -> R) -> R {
        f(&self.log.lock().unwrap())
    }
    /// The open attachment answers its `get_messages`: the session is live.
    fn sync(&self) {
        let id = self.log(|l| {
            l.writes
                .iter()
                .rev()
                .find(|w| w["type"] == "get_messages")
                .map(|w| w["id"].clone())
                .unwrap()
        });
        let line = json!({"type": "response", "command": "get_messages", "id": id,
            "success": true, "data": {"messages": []}});
        let mut bytes = serde_json::to_vec(&line).unwrap();
        bytes.push(b'\n');
        let tx = self.output.lock().unwrap();
        tx.as_ref().unwrap().unbounded_send(bytes).unwrap();
    }
}

struct Reader {
    rx: mpsc::UnboundedReceiver<Vec<u8>>,
    pending: Vec<u8>,
}

impl AsyncRead for Reader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut [u8],
    ) -> Poll<std::io::Result<usize>> {
        if self.pending.is_empty() {
            match Pin::new(&mut self.rx).poll_next(cx) {
                Poll::Ready(Some(b)) => self.pending = b,
                Poll::Ready(None) | Poll::Pending => return Poll::Pending,
            }
        }
        let n = buf.len().min(self.pending.len());
        buf[..n].copy_from_slice(&self.pending[..n]);
        self.pending.drain(..n);
        Poll::Ready(Ok(n))
    }
}

struct Recorder {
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
            self.log.lock().unwrap().writes.push(v);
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

impl Transport for Fake {
    async fn status(&self, _: &SessionRef) -> Result<SessionStatus> {
        Ok(SessionStatus {
            state: SessionState::Running,
            output_bytes: 0,
            exit_code: None,
        })
    }
    fn attach(&self, _: &SessionRef, _since: u64) -> Result<Attachment> {
        let (tx, rx) = mpsc::unbounded();
        *self.output.lock().unwrap() = Some(tx);
        Ok(Attachment {
            reader: Box::pin(Reader {
                rx,
                pending: Vec::new(),
            }),
            writer: Box::pin(Recorder {
                log: self.log.clone(),
                buf: Vec::new(),
            }),
            guard: Box::new(()),
        })
    }
    fn log(&self, _: &SessionRef, _since: u64) -> Result<LogStream> {
        Ok(LogStream {
            reader: Box::pin(Silent),
            guard: Box::new(()),
        })
    }
    async fn screenshot(&self, _: &SessionRef) -> Result<Screen> {
        anyhow::bail!("no screen")
    }
    async fn list(&self) -> Result<Vec<SessionInfo>> {
        Ok(self.rows.lock().unwrap().clone())
    }
    async fn hosts(&self) -> Result<Vec<String>> {
        Ok(vec!["ts://h1".into()])
    }
    async fn run(&self, spec: &RunSpec) -> Result<SessionRef> {
        self.log.lock().unwrap().runs.push(spec.clone());
        Ok(SessionRef::new(spec.host.clone(), "new1"))
    }
    async fn kill(&self, session: &SessionRef) -> Result<()> {
        self.log.lock().unwrap().kills.push(session.clone());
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

fn deck<'a>(
    cx: &'a mut TestAppContext,
    fake: &Fake,
    state: Option<std::path::PathBuf>,
) -> (Entity<DeckView>, &'a mut VisualTestContext) {
    // The engine runs on its own thread and wakes the window's tasks.
    cx.executor().allow_parking();
    cx.update(gpui_kit::init);
    let engine = Engine::spawn(
        SharedTransport::new(fake.clone()),
        state.map(nursery_core::engine::StateFile::read_write),
    );
    let (view, cx) = cx.add_window_view(|window, cx| {
        DeckView::new(crate::definition::builtin(), Some(engine), window, cx)
    });
    settle(cx, &view, "the first list", |v, _| {
        v.data()["deck"]["list_loaded"] == true
    });
    (view, cx)
}

/// Runs the window until `f` holds (the engine answers on its own thread).
fn settle(
    cx: &mut VisualTestContext,
    view: &Entity<DeckView>,
    what: &str,
    f: impl Fn(&DeckView, &App) -> bool,
) {
    let end = Instant::now() + Duration::from_secs(10);
    loop {
        cx.run_until_parked();
        if view.read_with(cx, |v, cx| f(v, cx)) {
            return;
        }
        assert!(Instant::now() < end, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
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

fn input_text(cx: &mut VisualTestContext, view: &Entity<DeckView>, id: &str) -> String {
    view.read_with(cx, |v, cx| v.inputs[id].read(cx).value().to_string())
}

fn set_input(cx: &mut VisualTestContext, view: &Entity<DeckView>, id: &str, text: &str) {
    let state = view.read_with(cx, |v, _| v.inputs[id].clone());
    cx.update(|window, cx| state.update(cx, |s, cx| s.set_value(text, window, cx)));
}

fn items_len(d: &Value, key: &str) -> usize {
    d.pointer(key).and_then(Value::as_array).map_or(0, Vec::len)
}

#[gpui_kit::test]
fn lists_follow_the_engine(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let (view, cx) = deck(cx, &fake, None);
    let d = data(cx, &view);
    assert!(items_len(&d, "/sessions") > 0);
    view.read_with(cx, |v, _| {
        assert_eq!(v.list_item_count("sessions"), items_len(&d, "/sessions"))
    });
    // Open a row (item scope): the transcript list tracks its items.
    let row = d["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == "s1")
        .cloned()
        .unwrap();
    action(cx, &view, json!("open_session"), Some(row));
    settle(cx, &view, "s1 open", |v, _| {
        v.data()["session"]["id"] == "s1" && items_len(v.data(), "/current/items") > 0
    });
    settle(cx, &view, "the transcript list", |v, _| {
        v.list_item_count("transcript") == items_len(v.data(), "/current/items")
    });
    // The row is selected in the list's items too.
    view.read_with(cx, |v, _| {
        let items = &v.lists["sessions"].items;
        assert!(
            items
                .iter()
                .any(|i| i["id"] == "s1" && i["selected"] == true)
        );
        assert_eq!(**items, *v.data()["sessions"].as_array().unwrap());
    });
}

#[gpui_kit::test]
fn composer_clears_only_what_was_sent(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let (view, cx) = deck(cx, &fake, None);
    action(
        cx,
        &view,
        json!({"name": "open_session", "host": "local", "session": "s1"}),
        None,
    );
    settle(cx, &view, "connecting", |_, _| {
        fake.log(|l| l.writes.iter().any(|w| w["type"] == "get_messages"))
    });
    // Not connected: Enter does nothing and the text stays.
    set_input(cx, &view, "input", "hello");
    cx.update(|window, cx| view.update(cx, |v, cx| v.submit("input", window, cx)));
    // The button's action runs even so: refused, the text stays.
    action(
        cx,
        &view,
        json!({"name": "send_prompt", "input": "input"}),
        None,
    );
    std::thread::sleep(Duration::from_millis(50));
    cx.run_until_parked();
    assert_eq!(input_text(cx, &view, "input"), "hello");
    assert!(fake.log(|l| !l.writes.iter().any(|w| w["type"] == "prompt")));

    // Live: Enter sends and clears.
    fake.sync();
    settle(cx, &view, "live", |v, _| {
        v.data()["session"]["connected"] == true
    });
    cx.update(|window, cx| view.update(cx, |v, cx| v.submit("input", window, cx)));
    settle(cx, &view, "the cleared input", |v, cx| {
        v.inputs["input"].read(cx).value().is_empty()
    });
    let prompts: Vec<Value> = fake.log(|l| {
        l.writes
            .iter()
            .filter(|w| w["type"] == "prompt")
            .cloned()
            .collect()
    });
    assert_eq!(prompts.len(), 1);
    assert_eq!(prompts[0]["message"], "hello");
}

#[gpui_kit::test]
fn sheet_stop_and_unresolved_actions(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let (view, cx) = deck(cx, &fake, None);

    // No session open and no item: nothing to stop, a notice says why.
    action(cx, &view, json!("stop_session"), None);
    let d = data(cx, &view);
    assert_eq!(d["deck"]["notice"]["level"], "error");
    assert!(fake.log(|l| l.kills.is_empty()));

    // The sheet: opened for a host, cwd from its textarea (empty: the
    // host's default directory); starting closes it.
    action(
        cx,
        &view,
        json!({"name": "begin_new_session", "host": "local"}),
        None,
    );
    let d = data(cx, &view);
    assert_eq!(d["deck"]["new_session"]["host"], "local");
    // The engine's data model has no sheet; a patch keeps it.
    action(
        cx,
        &view,
        json!({"name": "toggle_host", "value": "ts://h1"}),
        None,
    );
    settle(cx, &view, "the patch", |v, _| {
        v.data()["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["key"] == "host:ts://h1" && i["collapsed"] == true)
    });
    assert_eq!(data(cx, &view)["deck"]["new_session"]["host"], "local");
    let form = json!({"name": "new_session", "host": "{{ $.deck.new_session.host }}", "cwd": "{{ $.input.new-cwd }}"});
    action(cx, &view, form, None);
    assert_eq!(data(cx, &view)["deck"]["new_session"], Value::Null);
    settle(cx, &view, "the new session", |v, _| {
        v.data()["session"]["id"] == "new1"
    });
    let runs = fake.log(|l| l.runs.clone());
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].host, "local");
    assert_eq!(runs[0].cwd, None);

    // A read-only row's Stop asks first (item scope).
    let d = data(cx, &view);
    action(
        cx,
        &view,
        json!({"name": "set_filter", "field": "kinds", "value": "deck,pi_rpc,process"}),
        None,
    );
    settle(cx, &view, "every kind", |v, _| {
        v.data()["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["session_kind"] == "process")
    });
    let _ = d;
    let d = data(cx, &view);
    let proc_row = d["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["session_kind"] == "process")
        .cloned()
        .unwrap();
    action(cx, &view, json!("stop_session"), Some(proc_row.clone()));
    settle(cx, &view, "the confirmation", |v, _| {
        v.data()["deck"]["confirm_stop"]["id"] == proc_row["id"]
    });
    assert!(fake.log(|l| l.kills.is_empty()));
    action(cx, &view, json!("stop_session"), Some(proc_row.clone()));
    settle(cx, &view, "the kill", |_, _| {
        fake.log(|l| l.kills.len()) == 1
    });
}

#[gpui_kit::test]
fn collapsible_state_is_per_session(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let (view, cx) = deck(cx, &fake, None);
    action(
        cx,
        &view,
        json!({"name": "open_session", "host": "local", "session": "s1"}),
        None,
    );
    settle(cx, &view, "s1", |v, _| v.data()["session"]["id"] == "s1");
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
    settle(cx, &view, "s2", |v, _| v.data()["session"]["id"] == "s2");
    view.read_with(cx, |v, _| assert!(v.expanded.is_empty()));
}

#[gpui_kit::test]
fn filter_controls_show_saved_and_reset_values(cx: &mut TestAppContext) {
    let dir = std::env::temp_dir().join(format!("nursery-window-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("state.json");
    std::fs::write(&path, r#"{"filter": {"query": "make"}}"#).unwrap();
    let fake = Fake::new();
    let (view, cx) = deck(cx, &fake, Some(path.clone()));
    // The controls start from the saved values.
    assert_eq!(input_text(cx, &view, "filter-query"), "make");
    // Typing runs the query's `change` action.
    set_input(cx, &view, "filter-query", "worker");
    cx.update(|window, cx| view.update(cx, |v, cx| v.input_changed("filter-query", window, cx)));
    settle(cx, &view, "the query", |v, _| {
        v.data()["filter"]["query"] == "worker"
    });
    // Reset restores the default and the controls show it.
    action(cx, &view, json!("reset_filter"), None);
    settle(cx, &view, "the reset controls", |v, cx| {
        v.data()["filter"]["is_default"] == true
            && v.inputs["filter-query"].read(cx).value().is_empty()
    });
    let _ = std::fs::remove_dir_all(&dir);
}

#[gpui_kit::test]
fn rename_sheet(cx: &mut TestAppContext) {
    let fake = Fake::new();
    let (view, cx) = deck(cx, &fake, None);
    settle(cx, &view, "the list", |v, _| {
        v.data()["sessions"]
            .as_array()
            .is_some_and(|a| a.iter().any(|r| r["id"] == "s1"))
    });
    let row = |cx: &mut VisualTestContext| {
        data(cx, &view)["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == "s1")
            .cloned()
            .unwrap()
    };

    // Opened for a row; Cancel closes it without renaming.
    let r = row(cx);
    action(cx, &view, json!("begin_rename"), Some(r));
    let d = data(cx, &view);
    assert_eq!(d["deck"]["rename"]["id"], "s1");
    assert_eq!(d["deck"]["rename"]["label"], "s1");
    assert_eq!(d["deck"]["rename"]["title"], Value::Null);
    action(cx, &view, json!("cancel_rename"), None);
    assert_eq!(data(cx, &view)["deck"]["rename"], Value::Null);
    assert!(fake.log(|l| l.titles.is_empty()));

    // Renaming closes the sheet, sets the title, and the row shows it.
    let r = row(cx);
    action(cx, &view, json!("begin_rename"), Some(r));
    action(
        cx,
        &view,
        json!({"name": "rename_session", "host": "local", "session": "s1", "value": "  Fix the build  "}),
        None,
    );
    assert_eq!(data(cx, &view)["deck"]["rename"], Value::Null);
    settle(cx, &view, "the new label", |v, _| {
        v.data()["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["id"] == "s1" && r["label"] == "Fix the build")
    });
    assert_eq!(
        fake.log(|l| l.titles.clone()),
        [(SessionRef::new("local", "s1"), Some("Fix the build".into()))]
    );
    // The sheet starts from the current title.
    let r = row(cx);
    action(cx, &view, json!("begin_rename"), Some(r));
    assert_eq!(data(cx, &view)["deck"]["rename"]["title"], "Fix the build");

    // An empty title removes it: the row shows the id again.
    action(
        cx,
        &view,
        json!({"name": "rename_session", "host": "local", "session": "s1", "value": " "}),
        None,
    );
    settle(cx, &view, "the id label", |v, _| {
        v.data()["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["id"] == "s1" && r["label"] == "s1")
    });
    assert_eq!(
        fake.log(|l| l.titles.last().cloned()),
        Some((SessionRef::new("local", "s1"), None))
    );
}
