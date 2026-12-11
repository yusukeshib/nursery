//! The engine: every piece of state and behavior below the views. The
//! window (and later `nursery ctl` and `--headless`) is a client of it,
//! through [`EngineHandle`] and the [`protocol`].
//!
//! It owns the transport, the open session's driver and connection, the
//! transcript and its history (load earlier), the session list and its host
//! watchers, hosts, the filter and the persisted state (`state.json`),
//! collapsed hosts, notices, the busy state, a Stop waiting for its
//! confirmation, the open session's view (transcript, log, screen), the log
//! buffer and the screen, and builds the data model `$` from them (without
//! the client's `input` and view keys).
//!
//! It runs on its own thread with a single-threaded executor; the drivers
//! are runtime-agnostic futures (async-process / async-io), no tokio.
//!
//! One session driver at a time: opening a session drops the previous
//! driver (its command channel and task), which ends `run_session` (or
//! `run_tail`) and kills its attach (or log) process. The session itself
//! keeps running.
//!
//! How a session opens depends on its kind, taken from its list row:
//! - `deck` (namespace `pi-rpc`): attach, sync and full control;
//! - `pi_rpc` (another `pi --mode rpc`): read-only transcript from
//!   `babysit log`; the driver has no command channel at all;
//! - `process` (anything else, and sessions not in the list): read-only Log
//!   view, and a Screen view refreshed from `babysit screenshot` while shown.

pub mod patch;
pub mod protocol;

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::PathBuf;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use async_executor::{LocalExecutor, Task};
use async_io::Timer;
use futures::StreamExt as _;
use futures::channel::{mpsc, oneshot};
use futures::future::{Either, select};
use serde_json::{Value, json};

use crate::filter::{DeckState, Filter, SavedSession};
use crate::framing::Frame;
use crate::protocol::{Line, StreamingBehavior, command};
use crate::reducer::{NoticeLevel, Transcript, apply};
use crate::screen::Screen;
use crate::sessions::{self, POLL_INTERVAL, SessionKind, classify};
use crate::sync::{ConnState, Update, exit_text, run_session};
use crate::tail::{LogBuffer, TRANSCRIPT_STEP_BYTES, TailMode, fetch_earlier, run_tail};
use crate::transport::{SessionInfo, SessionRef, SessionState, SharedTransport, Transport as _};
use crate::watch::{HostEvent, HostSessions, watch_host};

pub use protocol::{Action, Event, Method, Op, Request, Response};

/// How often the Screen view takes a screenshot.
const SCREEN_INTERVAL: Duration = Duration::from_secs(1);
/// Changes are published at most this often (about 30 per second).
const PUBLISH_INTERVAL: Duration = Duration::from_millis(33);
/// How long opening a session waits for its row in the session list.
/// (Short in tests, where every host has reported at once.)
const PENDING_OPEN_TIMEOUT: Duration = if cfg!(test) {
    Duration::from_millis(200)
} else {
    Duration::from_secs(15)
};
/// While a read-only backlog is replayed: how often its progress is shown.
const PROGRESS_INTERVAL: Duration = Duration::from_millis(500);

/// The open session's view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    Transcript,
    Log,
    Screen,
}

impl View {
    pub fn as_str(self) -> &'static str {
        match self {
            View::Transcript => "transcript",
            View::Log => "log",
            View::Screen => "screen",
        }
    }
}

/// The open session's connection, shown through `$.session`.
#[derive(Debug, Clone)]
pub struct Connection {
    pub host: String,
    pub id: String,
    pub kind: SessionKind,
    pub state: ConnState,
    pub offset: u64,
    /// While replaying the backlog of a read-only session: the start of the
    /// replay and the output size when reading began. Cleared once the
    /// offset reaches the end; until then the view is not redrawn per batch.
    pub catch_up: Option<(u64, u64)>,
}

impl Connection {
    pub fn new(session: &SessionRef, kind: SessionKind) -> Self {
        Self {
            host: session.host.clone(),
            id: session.id.clone(),
            kind,
            state: ConnState::Connecting,
            offset: 0,
            catch_up: None,
        }
    }
    /// Replay progress in percent while catching up.
    fn loading_percent(&self) -> Option<u64> {
        let (start, end) = self.catch_up?;
        let total = end.saturating_sub(start).max(1);
        Some(self.offset.saturating_sub(start).min(total) * 100 / total)
    }
    pub fn session_ref(&self) -> SessionRef {
        SessionRef::new(self.host.clone(), self.id.clone())
    }
    /// Synced and attached (deck) or reading (read-only kinds).
    pub fn is_live(&self) -> bool {
        self.state == ConnState::Live
    }
    /// The status and its text.
    fn status(&self) -> (&'static str, String) {
        match &self.state {
            ConnState::Connecting => ("connecting", "connecting…".to_owned()),
            ConnState::Live => match self.loading_percent() {
                Some(p) => ("loading", format!("loading history… {p}%")),
                None => ("live", "live".to_owned()),
            },
            ConnState::Reconnecting { offset } => {
                ("reconnecting", format!("reconnecting from offset {offset}"))
            }
            ConnState::Exited(s) => ("exited", format!("session {}", exit_text(s))),
            ConnState::Error(e) => ("error", format!("error: {e}")),
        }
    }
    /// `$.session` for bindings.
    fn to_value(&self, streaming: bool, view: View, stop_pending: bool) -> Value {
        let (status, text) = self.status();
        let (exit_state, exit_code) = match &self.state {
            ConnState::Exited(s) => (
                Some(match &s.state {
                    SessionState::Running => "running".to_owned(),
                    SessionState::Stopped(x) => x.clone(),
                }),
                s.exit_code,
            ),
            _ => (None, None),
        };
        let live = self.is_live();
        let writable = !self.kind.is_read_only();
        let kind_label = match self.kind {
            SessionKind::Deck => "pi",
            SessionKind::PiRpc => "pi (read-only)",
            SessionKind::Process => "process (read-only)",
        };
        json!({
            "open": true,
            "host_label": sessions::host_label(&self.host),
            "kind_label": kind_label,
            "show_transcript": view == View::Transcript && status != "loading",
            "can_stop": status != "exited" && !stop_pending,
            "running": status != "exited",
            "connected": live && writable,
            "live": live,
            "connecting": status == "connecting",
            "loading": status == "loading",
            "reconnecting": status == "reconnecting",
            "exited": status == "exited",
            "can_abort": live && writable && streaming,
            "kind": self.kind.as_str(),
            "writable": writable,
            "read_only": !writable,
            "is_process": self.kind == SessionKind::Process,
            "view": view.as_str(),
            "view_transcript": view == View::Transcript,
            "view_log": view == View::Log,
            "view_screen": view == View::Screen,
            "stop_pending": stop_pending,
            "stop_label": stop_label(stop_pending),
            "host": self.host,
            "id": self.id,
            "status": status,
            "status_text": text,
            "offset": self.offset,
            "reconnect_offset": match &self.state {
                ConnState::Reconnecting { offset } => Some(*offset),
                _ => None,
            },
            "exit_state": exit_state,
            "exit_code": exit_code,
            "error": match &self.state {
                ConnState::Error(e) => Some(e.clone()),
                _ => None,
            },
        })
    }
}

fn stop_label(pending: bool) -> &'static str {
    if pending { "Confirm Stop" } else { "Stop" }
}

// -- Handle ------------------------------------------------------------------

/// A client's handle on a running engine. The engine stops when every
/// handle is dropped.
#[derive(Clone)]
pub struct EngineHandle {
    tx: mpsc::UnboundedSender<Msg>,
    next_id: Arc<AtomicU64>,
}

enum Msg {
    Request(Request, oneshot::Sender<Response>),
    Subscribe(mpsc::UnboundedSender<Event>),
    /// Runs a closure on the engine (tests: inspecting it, or applying
    /// driver updates as if the open session's driver sent them).
    #[cfg(test)]
    With(Box<dyn FnOnce(&mut Engine) + Send>),
}

impl EngineHandle {
    /// Sends a request; the response arrives on the returned channel (which
    /// is canceled when the engine has stopped).
    pub fn request(&self, request: Request) -> oneshot::Receiver<Response> {
        let (tx, rx) = oneshot::channel();
        let _ = self.tx.unbounded_send(Msg::Request(request, tx));
        rx
    }

    /// Events: a snapshot of the data model, then its patches.
    pub fn subscribe(&self) -> mpsc::UnboundedReceiver<Event> {
        let (tx, rx) = mpsc::unbounded();
        let _ = self.tx.unbounded_send(Msg::Subscribe(tx));
        rx
    }

    /// Sends `method` with a fresh id: its result, or the error message.
    pub fn call(
        &self,
        method: Method,
    ) -> impl Future<Output = Result<Value, String>> + Send + 'static {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let rx = self.request(Request { id, method });
        async move {
            match rx.await {
                Ok(r) => r.result,
                Err(_) => Err("the engine has stopped".to_owned()),
            }
        }
    }

    /// Runs an action (see [`Method::Action`]).
    pub fn action(
        &self,
        action: Action,
    ) -> impl Future<Output = Result<Value, String>> + Send + 'static {
        self.call(Method::Action(action))
    }

    /// Runs `f` on the engine thread and returns its result.
    #[cfg(test)]
    fn with<R: Send + 'static>(&self, f: impl FnOnce(&mut Engine) -> R + Send + 'static) -> R {
        let (tx, rx) = oneshot::channel();
        let _ = self.tx.unbounded_send(Msg::With(Box::new(move |e| {
            let _ = tx.send(f(e));
        })));
        futures::executor::block_on(rx).expect("engine running")
    }
}

/// The data model of a session shown without an engine (`ui render`):
/// `connection` with `transcript`, and the session list `sessions`.
pub fn render_data(
    connection: Connection,
    transcript: Transcript,
    sessions: Option<Vec<SessionInfo>>,
) -> Value {
    let engine = Engine::new(None, None);
    let mut e = engine.borrow_mut();
    e.connection = Some(connection);
    e.transcript = transcript;
    if let Some(rows) = sessions {
        e.sessions = rows;
        e.list_loaded = true;
    }
    e.data()
}

// -- Engine ------------------------------------------------------------------

/// The running driver of the open session.
struct Driver {
    session: SessionRef,
    /// `None` for read-only kinds: nothing can be written to them.
    commands: Option<mpsc::UnboundedSender<Value>>,
    /// Set when the driver has returned (session exited, or an error).
    done: Rc<Cell<bool>>,
    run: Task<()>,
    /// Applies the driver's updates.
    pump: Task<()>,
    /// Screenshot poller while a process's Screen view is shown.
    screen: Option<Task<()>>,
}

/// Answers one request.
struct Reply {
    id: u64,
    tx: oneshot::Sender<Response>,
}

impl Reply {
    fn send(self, result: Result<Value, String>) {
        let _ = self.tx.send(Response {
            id: self.id,
            result,
        });
    }
}

/// The engine's state. Lives on the engine thread in an
/// `Rc<RefCell<Engine>>`; no borrow is held across an await.
pub struct Engine {
    this: Weak<RefCell<Engine>>,
    ex: Rc<LocalExecutor<'static>>,
    /// `None` in `ui render`: no list, no sessions.
    transport: Option<SharedTransport>,
    driver: Option<Driver>,
    connection: Option<Connection>,
    transcript: Transcript,
    sessions: Vec<SessionInfo>,
    /// Remote hosts from `babysit hosts`.
    hosts: Vec<String>,
    list_error: Option<String>,
    hosts_error: Option<String>,
    list_loaded: bool,
    busy: Option<String>,
    /// Result of the last session action: (`info` or `error`, text).
    notice: Option<(&'static str, String)>,
    refresh: Option<mpsc::UnboundedSender<()>>,
    pollers: Vec<Task<()>>,
    /// Session list filter, persisted to `state_file`.
    filter: Filter,
    /// `~/.config/nursery/state.json`; `None`: not persisted.
    state_file: Option<StateFile>,
    /// Hosts whose sidebar section is closed (persisted).
    collapsed_hosts: Vec<String>,
    /// A Stop of a read-only session waiting for its confirming call.
    pending_stop: Option<SessionRef>,
    /// A session to open once the first list tells its kind.
    pending_open: Option<SessionRef>,
    /// Deck sessions nursery has titled (or tried to) from a prompt.
    titled: HashSet<SessionRef>,
    /// The session opened last (persisted).
    last_session: Option<SessionRef>,
    /// `restore_session` waiting for the last session's list row.
    pending_restore: Option<SessionRef>,
    /// Lines a read-only transcript was built from (to rebuild it when
    /// earlier output is loaded).
    history: Vec<Line>,
    /// Where the read-only transcript's output starts, when it does not
    /// start at byte 0.
    history_from: Option<u64>,
    loading_earlier: Option<Task<()>>,
    /// Transcript items added at the front by loading earlier output since
    /// the session opened (`$.current.prepended`): clients keep their scroll
    /// position with it.
    prepended: u64,
    /// Last progress redraw while replaying a read-only backlog.
    last_progress: Option<Instant>,
    view: View,
    log: LogBuffer,
    screen: Option<Screen>,
    screen_error: Option<String>,
    // Publishing.
    dirty: bool,
    kicked: bool,
    kick: mpsc::UnboundedSender<()>,
    kick_rx: Option<mpsc::UnboundedReceiver<()>>,
    publisher: Option<Task<()>>,
    published: Value,
    rev: u64,
    subscribers: Vec<mpsc::UnboundedSender<Event>>,
}

/// Where the engine persists its state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateFile {
    pub path: PathBuf,
    /// Load only: a headless render must not change the app's saved state.
    pub read_only: bool,
}

impl StateFile {
    /// Loaded at start and saved on every change (the app).
    pub fn read_write(path: PathBuf) -> Self {
        Self {
            path,
            read_only: false,
        }
    }

    /// Loaded at start, never written (`ui render --live`).
    pub fn read_only(path: PathBuf) -> Self {
        Self {
            path,
            read_only: true,
        }
    }
}

impl Engine {
    /// Starts an engine on its own thread. With `state`, the persisted
    /// state (filter, collapsed hosts, last session) is loaded from it, and
    /// saved to it unless it is read-only.
    pub fn spawn(transport: SharedTransport, state: Option<StateFile>) -> EngineHandle {
        let (tx, rx) = mpsc::unbounded();
        std::thread::Builder::new()
            .name("nursery-engine".into())
            .spawn(move || run_thread(transport, state, rx))
            .expect("spawning the engine thread");
        EngineHandle {
            tx,
            next_id: Arc::new(AtomicU64::new(1)),
        }
    }

    fn new(transport: Option<SharedTransport>, state_file: Option<StateFile>) -> Rc<RefCell<Self>> {
        let (state, state_error) = match &state_file {
            None => (DeckState::default(), None),
            Some(StateFile { path: p, .. }) => match std::fs::read_to_string(p) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => (DeckState::default(), None),
                Err(e) => (
                    DeckState::default(),
                    Some(format!("cannot read {}: {e}", p.display())),
                ),
                Ok(text) => match DeckState::parse(&text) {
                    Ok(s) => (s, None),
                    Err(e) => (
                        DeckState::default(),
                        Some(format!(
                            "{} is invalid ({e}); default filter in use",
                            p.display()
                        )),
                    ),
                },
            },
        };
        let (kick, kick_rx) = mpsc::unbounded();
        let engine = Rc::new_cyclic(|this| {
            RefCell::new(Self {
                this: this.clone(),
                ex: Rc::new(LocalExecutor::new()),
                transport,
                driver: None,
                connection: None,
                transcript: Transcript::new(),
                sessions: Vec::new(),
                hosts: Vec::new(),
                list_error: None,
                hosts_error: None,
                list_loaded: false,
                busy: None,
                notice: None,
                refresh: None,
                pollers: Vec::new(),
                filter: state.filter,
                state_file,
                collapsed_hosts: state.collapsed_hosts,
                pending_stop: None,
                pending_open: None,
                titled: HashSet::new(),
                last_session: state.last_session.map(|s| SessionRef::new(s.host, s.id)),
                pending_restore: None,
                history: Vec::new(),
                history_from: None,
                loading_earlier: None,
                prepended: 0,
                last_progress: None,
                view: View::Transcript,
                log: LogBuffer::default(),
                screen: None,
                screen_error: None,
                dirty: false,
                kicked: false,
                kick,
                kick_rx: Some(kick_rx),
                publisher: None,
                published: Value::Null,
                rev: 0,
                subscribers: Vec::new(),
            })
        });
        {
            let mut e = engine.borrow_mut();
            if let Some(err) = state_error {
                e.set_notice("error", err);
            }
            e.published = e.data();
        }
        engine
    }

    /// Spawns a task on the engine's executor with a weak reference to the
    /// engine.
    fn spawn_task<F>(&self, f: impl FnOnce(Weak<RefCell<Engine>>) -> F) -> Task<()>
    where
        F: Future<Output = ()> + 'static,
    {
        self.ex.spawn(f(self.this.clone()))
    }

    /// Starts the publisher and, with a transport, the session list.
    fn start(&mut self) {
        let kick_rx = self.kick_rx.take().expect("started once");
        self.publisher = Some(self.spawn_task(|weak| publisher(weak, kick_rx)));
        if let Some(t) = self.transport.clone() {
            self.start_polling(t);
        }
    }

    /// The tasks to drop when the engine stops.
    fn shutdown(&mut self) -> Vec<Task<()>> {
        let mut tasks = std::mem::take(&mut self.pollers);
        if let Some(d) = self.driver.take() {
            tasks.extend([d.run, d.pump]);
            tasks.extend(d.screen);
        }
        tasks.extend(self.loading_earlier.take());
        tasks.extend(self.publisher.take());
        self.subscribers.clear();
        tasks
    }

    // -- Publishing ----------------------------------------------------------

    /// The data model changed: publish it soon.
    fn mark(&mut self) {
        self.dirty = true;
        if !self.kicked {
            self.kicked = true;
            let _ = self.kick.unbounded_send(());
        }
    }

    /// Publishes the changes since the last revision as one patch.
    fn publish(&mut self) {
        self.kicked = false;
        if !self.dirty {
            return;
        }
        self.dirty = false;
        let data = self.data();
        let ops = patch::diff(&self.published, &data);
        self.published = data;
        if ops.is_empty() {
            return;
        }
        self.rev += 1;
        let event = Event::Patch { rev: self.rev, ops };
        self.subscribers
            .retain(|s| s.unbounded_send(event.clone()).is_ok());
    }

    fn subscribe(&mut self, tx: mpsc::UnboundedSender<Event>) {
        self.publish();
        let snapshot = Event::Snapshot {
            rev: self.rev,
            data: self.published.clone(),
        };
        if tx.unbounded_send(snapshot).is_ok() {
            self.subscribers.push(tx);
        }
    }

    /// Publishes pending changes and answers with the revision showing them.
    fn done(&mut self, reply: Reply, result: Result<Value, String>) {
        self.mark();
        self.publish();
        let rev = self.rev;
        reply.send(result.map(|extra| {
            let mut v = json!({"rev": rev});
            if let Value::Object(m) = extra {
                v.as_object_mut().expect("object").extend(m);
            }
            v
        }));
    }

    // -- Requests ------------------------------------------------------------

    fn handle(&mut self, request: Request, tx: oneshot::Sender<Response>) {
        let reply = Reply { id: request.id, tx };
        match request.method {
            Method::State => reply.send(Ok(self.data())),
            Method::Subscribe => reply.send(Err(
                "subscribe is served by the control socket; in-process clients use EngineHandle::subscribe"
                    .into(),
            )),
            Method::Screenshot(_) => reply.send(Err("screenshot is not available yet".into())),
            Method::Action(a) => self.action(a, reply),
        }
    }

    fn action(&mut self, action: Action, reply: Reply) {
        // Any other action cancels a Stop waiting for confirmation.
        if !matches!(action, Action::StopSession { .. }) && self.pending_stop.take().is_some() {
            self.notice = None;
        }
        let result = match action {
            Action::SendPrompt { text } => self.send_prompt(&text),
            Action::Abort => self.send(command::abort()),
            Action::SendRpc { rpc } => self.send(rpc),
            Action::OpenSession { host, id } => {
                self.open_session(SessionRef::new(host, id));
                Ok(())
            }
            Action::RestoreSession => {
                self.restore_session();
                Ok(())
            }
            Action::RenameSession { host, id, title } => {
                return self.rename_session(SessionRef::new(host, id), title, reply);
            }
            Action::NewSession { host, cwd } => return self.new_session(host, cwd, reply),
            Action::StopSession { host, id } => {
                return self.stop_session(SessionRef::new(host, id), reply);
            }
            Action::ToggleHost { host } => {
                match self.collapsed_hosts.iter().position(|h| *h == host) {
                    Some(i) => {
                        self.collapsed_hosts.remove(i);
                    }
                    None => self.collapsed_hosts.push(host),
                }
                self.save_state();
                Ok(())
            }
            Action::SetFilter { field, value } => self.change_filter(|f| f.set(&field, &value)),
            Action::ToggleFilter { field, value } => {
                self.change_filter(|f| f.toggle(&field, value.as_deref()))
            }
            Action::ResetFilter => self.change_filter(|f| {
                *f = Filter::default();
                Ok(())
            }),
            Action::SetView { view } => self.set_view(&view),
            Action::LoadEarlier => return self.load_earlier(reply),
        };
        self.done(reply, result.map(|()| json!({})));
    }

    // -- Session list --------------------------------------------------------

    /// Polls the session list every [`POLL_INTERVAL`] (or sooner after
    /// [`Self::request_refresh`]), and the hosts until they load once. The
    /// two are independent, so a slow or failing `hosts` call does not delay
    /// the list.
    fn start_polling(&mut self, transport: SharedTransport) {
        let (tx, mut rx) = mpsc::unbounded::<()>();
        self.refresh = Some(tx);
        let t = transport.clone();
        let hosts = self.spawn_task(|weak| async move {
            loop {
                let r = t.hosts().await;
                let loaded = r.is_ok();
                let Some(e) = weak.upgrade() else { return };
                e.borrow_mut().set_hosts(r);
                if loaded {
                    return;
                }
                drop(e);
                Timer::after(POLL_INTERVAL).await;
            }
        });
        // `babysit events` per host when the transport has it; else polling.
        if let Ok(probe) = transport.events("local") {
            drop(probe);
            let watch = self.spawn_task(|weak| watch_sessions(weak, transport));
            self.pollers = vec![hosts, watch];
            return;
        }
        let list = self.spawn_task(|weak| async move {
            loop {
                let r = transport.list().await;
                let ok = r.is_ok();
                {
                    let Some(e) = weak.upgrade() else { return };
                    let mut e = e.borrow_mut();
                    if ok {
                        e.list_error = None;
                    }
                    e.set_sessions(r);
                }
                let timer = Timer::after(POLL_INTERVAL);
                let next = rx.next();
                futures::pin_mut!(timer, next);
                if let Either::Right((None, _)) = select(timer, next).await {
                    return;
                }
                // Coalesce refresh requests made meanwhile.
                while let Ok(()) = rx.try_recv() {}
            }
        });
        self.pollers = vec![hosts, list];
    }

    /// Polls the session list now.
    fn request_refresh(&self) {
        if let Some(tx) = &self.refresh {
            let _ = tx.unbounded_send(());
        }
    }

    fn set_sessions(&mut self, result: anyhow::Result<Vec<SessionInfo>>) {
        match result {
            // Unchanged list (the usual case): nothing to publish.
            Ok(rows)
                if self.list_loaded
                    && self.list_error.is_none()
                    && self.pending_open.is_none()
                    && self.pending_restore.is_none()
                    && rows == self.sessions =>
            {
                return;
            }
            Ok(rows) => {
                self.sessions = rows;
            }
            // The last list is kept.
            Err(e) => self.list_error = Some(format!("session list failed: {e:#}")),
        }
        self.list_loaded = true;
        // Hosts report separately: wait for the session's own row.
        if let Some(s) = self.pending_open.take() {
            self.open_session(s);
        }
        if let Some(s) = self.pending_restore.take() {
            if self.is_listed(&s) {
                self.open_session(s);
            } else {
                self.pending_restore = Some(s);
            }
        }
        self.mark();
    }

    /// Reopens the session opened last once the list shows it. Hosts
    /// report separately, so it waits up to [`PENDING_OPEN_TIMEOUT`] for its
    /// row; a session no longer listed is not opened.
    fn restore_session(&mut self) {
        let Some(session) = self.last_session.clone() else {
            return;
        };
        if self.connection.is_some() || self.pending_open.is_some() {
            return;
        }
        if self.is_listed(&session) {
            return self.open_session(session);
        }
        self.pending_restore = Some(session.clone());
        self.spawn_task(|weak| async move {
            Timer::after(PENDING_OPEN_TIMEOUT).await;
            let Some(e) = weak.upgrade() else { return };
            let mut e = e.borrow_mut();
            if e.pending_restore.as_ref() == Some(&session) {
                e.pending_restore = None;
            }
        })
        .detach();
    }

    fn is_listed(&self, session: &SessionRef) -> bool {
        self.sessions
            .iter()
            .any(|s| s.host == session.host && s.id == session.id)
    }

    fn set_hosts(&mut self, result: anyhow::Result<Vec<String>>) {
        match result {
            Ok(hosts) => {
                self.hosts = hosts;
                self.hosts_error = None;
            }
            Err(e) => self.hosts_error = Some(format!("babysit hosts failed: {e:#}")),
        }
        self.mark();
    }

    /// `local`, then the remote hosts.
    fn host_options(&self) -> Vec<String> {
        let mut out = vec!["local".to_owned()];
        out.extend(self.hosts.iter().filter(|h| *h != "local").cloned());
        out
    }

    /// Hosts in sidebar order: `local`, `babysit hosts`, then hosts only
    /// seen in the list; only the filter's hosts when it names some.
    fn sidebar_hosts(&self) -> Vec<String> {
        let mut out = self.host_options();
        for s in &self.sessions {
            if !out.contains(&s.host) {
                out.push(s.host.clone());
            }
        }
        if !self.filter.hosts.is_empty() {
            out.retain(|h| self.filter.hosts.contains(h));
        }
        out
    }

    // -- The open session ----------------------------------------------------

    /// The kind of `session` from its list row. Sessions not in the list are
    /// treated as processes (read-only), so nursery never writes to a
    /// session it cannot classify.
    /// The session's title from its list row.
    fn title_of(&self, session: &SessionRef) -> Option<&str> {
        self.sessions
            .iter()
            .find(|s| s.host == session.host && s.id == session.id)
            .and_then(|s| s.title.as_deref())
    }

    fn kind_of(&self, session: &SessionRef) -> SessionKind {
        self.sessions
            .iter()
            .find(|s| s.host == session.host && s.id == session.id)
            .map(classify)
            .or_else(|| {
                self.connection
                    .as_ref()
                    .filter(|c| c.host == session.host && c.id == session.id)
                    .map(|c| c.kind)
            })
            .unwrap_or(SessionKind::Process)
    }

    /// Opens `session` with the kind of its list row (see [`Self::kind_of`]),
    /// once the first list has arrived.
    fn open_session(&mut self, session: SessionRef) {
        // Any open replaces a pending restore.
        self.pending_restore = None;
        // Its kind comes from its list row. Each host's list arrives on its
        // own, so a session not listed yet waits for its row, up to
        // PENDING_OPEN_TIMEOUT (then it opens as what the list says now).
        if self.transport.is_some() && !self.is_listed(&session) {
            let first = self.pending_open.as_ref() != Some(&session);
            self.pending_open = Some(session.clone());
            if first {
                self.spawn_task(|weak| async move {
                    Timer::after(PENDING_OPEN_TIMEOUT).await;
                    let Some(e) = weak.upgrade() else { return };
                    let mut e = e.borrow_mut();
                    if e.pending_open.as_ref() == Some(&session) {
                        e.pending_open = None;
                        let kind = e.kind_of(&session);
                        e.open_session_as(session, kind);
                        e.mark();
                    }
                })
                .detach();
            }
            return;
        }
        self.pending_open = None;
        let kind = self.kind_of(&session);
        self.open_session_as(session, kind);
    }

    /// Opens `session` as `kind`, replacing the open one. Opening the open
    /// session again only reconnects when its driver has stopped.
    fn open_session_as(&mut self, session: SessionRef, kind: SessionKind) {
        if self
            .driver
            .as_ref()
            .is_some_and(|d| d.session == session && !d.done.get())
        {
            return;
        }
        self.close_session();
        self.pending_restore = None;
        if self.last_session.as_ref() != Some(&session) {
            self.last_session = Some(session.clone());
            self.save_state();
        }
        let Some(transport) = self.transport.clone() else {
            self.set_notice("error", "cannot open sessions here (no transport)");
            return self.mark();
        };
        self.transcript = Transcript::new();
        self.history = Vec::new();
        self.history_from = None;
        self.loading_earlier = None;
        self.prepended = 0;
        self.log = LogBuffer::default();
        self.screen = None;
        self.screen_error = None;
        self.view = match kind {
            SessionKind::Process => View::Log,
            _ => View::Transcript,
        };
        self.connection = Some(Connection::new(&session, kind));
        let (up_tx, mut up_rx) = mpsc::unbounded();
        let target = session.clone();
        let done = Rc::new(Cell::new(false));
        let done_flag = done.clone();
        let (commands, run) = match kind {
            SessionKind::Deck => {
                let (cmd_tx, cmd_rx) = mpsc::unbounded();
                let run = self.ex.spawn(async move {
                    if let Err(e) = run_session(&transport, target, cmd_rx, up_tx).await {
                        eprintln!("nursery: session driver: {e:#}");
                    }
                    done_flag.set(true);
                });
                (Some(cmd_tx), run)
            }
            SessionKind::PiRpc | SessionKind::Process => {
                let mode = if kind == SessionKind::PiRpc {
                    TailMode::Transcript
                } else {
                    TailMode::Log
                };
                let run = self.ex.spawn(async move {
                    if let Err(e) = run_tail(&transport, target, mode, up_tx).await {
                        eprintln!("nursery: read-only driver: {e:#}");
                    }
                    done_flag.set(true);
                });
                (None, run)
            }
        };
        let pump = self.spawn_task(|weak| async move {
            while let Some(u) = up_rx.next().await {
                // Apply everything available as one batch.
                let mut batch = vec![u];
                while let Ok(u) = up_rx.try_recv() {
                    batch.push(u);
                }
                let Some(e) = weak.upgrade() else { break };
                e.borrow_mut().apply_updates(batch);
            }
        });
        self.driver = Some(Driver {
            session,
            commands,
            done,
            run,
            pump,
            screen: None,
        });
        self.last_progress = None;
        self.mark();
    }

    /// Ends the open session's driver. The session keeps running.
    fn close_session(&mut self) {
        // Closing the command channel makes `run_session` return; dropping
        // its task also cancels it while it waits elsewhere (status,
        // reconnect delay). Either way the attachment is dropped, which kills
        // the attach process. The pump goes too, so late updates of the old
        // session never reach the new transcript.
        drop(self.driver.take());
    }

    /// Applies a batch of session updates.
    fn apply_updates(&mut self, updates: Vec<Update>) {
        let Some(conn) = self.connection.as_mut() else {
            return;
        };
        for u in &updates {
            match u {
                Update::Tail {
                    start,
                    output_bytes,
                } => {
                    conn.state = ConnState::Live;
                    conn.catch_up = (*output_bytes > *start).then_some((*start, *output_bytes));
                    if conn.kind == SessionKind::PiRpc {
                        self.history_from = (*start > 0).then_some(*start);
                    }
                }
                Update::Line(line) if conn.kind == SessionKind::PiRpc => {
                    self.history.push(line.clone());
                }
                Update::Reset { .. } => conn.state = ConnState::Live,
                Update::State(s) => conn.state = s.clone(),
                Update::Offset(o) => conn.offset = *o,
                Update::LogLine(text) => self.log.push(text.clone()),
                _ => {}
            }
            u.apply_to(&mut self.transcript);
        }
        // Replaying the backlog: publishing per batch scrolled the
        // transcript through the whole history for seconds. Publish only a
        // progress status (throttled) until the offset reaches the output
        // size at open, then the whole transcript once.
        if let Some((_, end)) = conn.catch_up {
            let exited = updates.iter().any(|u| {
                matches!(
                    u,
                    Update::State(ConnState::Exited(_)) | Update::State(ConnState::Error(_))
                )
            });
            if conn.offset < end && !exited {
                let now = Instant::now();
                if self
                    .last_progress
                    .is_none_or(|t| now.duration_since(t) >= PROGRESS_INTERVAL)
                {
                    self.last_progress = Some(now);
                    self.mark();
                }
                return;
            }
            conn.catch_up = None;
            self.last_progress = None;
        }
        if updates
            .iter()
            .any(|u| matches!(u, Update::State(ConnState::Exited(_))))
        {
            self.request_refresh();
        }
        self.mark();
    }

    /// Reads the output before what a read-only transcript shows (one
    /// [`TRANSCRIPT_STEP_BYTES`] step) and rebuilds the transcript with it.
    /// The reply comes when it is shown (or failed, or not possible).
    fn load_earlier(&mut self, reply: Reply) {
        let (Some(until), None, Some(transport), Some(conn)) = (
            self.history_from,
            self.loading_earlier.as_ref(),
            self.transport.clone(),
            self.connection.as_ref(),
        ) else {
            return self.done(reply, Ok(json!({})));
        };
        if conn.catch_up.is_some() {
            return self.done(reply, Ok(json!({})));
        }
        let session = conn.session_ref();
        let from = until.saturating_sub(TRANSCRIPT_STEP_BYTES);
        self.loading_earlier = Some(self.spawn_task(|weak| async move {
            let r = fetch_earlier(&transport, &session, from, until).await;
            let Some(e) = weak.upgrade() else { return };
            let mut e = e.borrow_mut();
            e.loading_earlier = None;
            // Another session was opened meanwhile.
            if e.connection.as_ref().map(Connection::session_ref) != Some(session)
                || e.history_from != Some(until)
            {
                return e.done(reply, Ok(json!({})));
            }
            let result = match r {
                Ok(frames) => {
                    e.prepend_history(frames, from);
                    Ok(json!({}))
                }
                Err(err) => {
                    let text = format!("loading earlier output failed: {err:#}");
                    e.set_notice("error", text.clone());
                    Err(text)
                }
            };
            e.done(reply, result);
        }));
        self.mark();
    }

    fn prepend_history(&mut self, frames: Vec<Frame>, from: u64) {
        let old_count = self.transcript.items.len();
        let mut lines: Vec<Line> = frames.iter().map(|f| Line::parse(&f.bytes)).collect();
        lines.append(&mut self.history);
        let mut t = Transcript::new();
        for l in &lines {
            apply(&mut t, l);
        }
        self.history = lines;
        self.history_from = (from > 0).then_some(from);
        self.prepended += t.items.len().saturating_sub(old_count) as u64;
        self.transcript = t;
        self.mark();
    }

    /// Sends a pi command through the open session's driver. While it
    /// reconnects, commands wait and go out once attached again. An
    /// `extension_ui_response` marks its dialog as answered. Nothing is
    /// ever written to a read-only session.
    fn send(&mut self, cmd: Value) -> Result<(), String> {
        let ty = cmd.get("type").and_then(Value::as_str).unwrap_or("command");
        let commands = match &self.driver {
            Some(d) => match &d.commands {
                Some(c) => Some(c),
                None => {
                    let text = format!("read-only session: {ty} not sent");
                    self.transcript
                        .push_notice(NoticeLevel::Warning, text.clone());
                    return Err(text);
                }
            },
            None => None,
        };
        let sent = commands.is_some_and(|c| c.unbounded_send(cmd.clone()).is_ok());
        if !sent {
            let text = format!("not connected: {ty} not sent");
            self.transcript
                .push_notice(NoticeLevel::Warning, text.clone());
            return Err(text);
        }
        if cmd.get("type").and_then(Value::as_str) == Some("extension_ui_response")
            && let Some(id) = cmd.get("id").and_then(Value::as_str)
        {
            self.transcript.extension_ui_responded(id, &cmd);
        }
        Ok(())
    }

    fn send_prompt(&mut self, text: &str) -> Result<(), String> {
        if text.trim().is_empty() {
            return Err("send_prompt: empty prompt".into());
        }
        // The client keeps the text until it is sent.
        if let Some(c) = &self.connection
            && !c.is_live()
        {
            let text = format!("not connected ({}): prompt not sent", c.status().1);
            self.transcript
                .push_notice(NoticeLevel::Warning, text.clone());
            return Err(text);
        }
        let behavior = self
            .transcript
            .streaming
            .then_some(StreamingBehavior::Steer);
        self.send(command::prompt(text, behavior))?;
        self.title_from_prompt(text);
        Ok(())
    }

    /// Sets (or with `None` removes) `session`'s title. A session renamed
    /// here is never titled from a prompt afterwards.
    fn rename_session(&mut self, session: SessionRef, title: Option<String>, reply: Reply) {
        let Some(transport) = self.transport.clone() else {
            let r = self.fail("cannot rename sessions here (no transport)");
            return self.done(reply, r.map(|()| json!({})));
        };
        let title = title.map(|t| t.trim().to_owned()).filter(|t| !t.is_empty());
        self.titled.insert(session.clone());
        self.spawn_task(|weak| async move {
            let r = transport.set_title(&session, title.as_deref()).await;
            let Some(e) = weak.upgrade() else { return };
            let mut e = e.borrow_mut();
            let result = match r {
                Ok(()) => {
                    e.request_refresh();
                    Ok(json!({}))
                }
                Err(err) => e
                    .fail(format!(
                        "renaming {} on {} failed (babysit 0.22.0 or newer is needed): {err:#}",
                        session.id, session.host
                    ))
                    .map(|()| json!({})),
            };
            e.mark();
            e.done(reply, result);
        })
        .detach();
    }

    /// Names a deck session without a title after the first line of the
    /// prompt sent to it (`babysit title`), once per session. Best effort:
    /// a babysit without titles (older than 0.22.0) just leaves it unnamed.
    fn title_from_prompt(&mut self, text: &str) {
        let Some(session) = self.connection.as_ref().map(Connection::session_ref) else {
            return;
        };
        if self.title_of(&session).is_some() || !self.titled.insert(session.clone()) {
            return;
        }
        let Some(title) = text.lines().map(str::trim).find(|l| !l.is_empty()) else {
            return;
        };
        let Some(transport) = self.transport.clone() else {
            return;
        };
        let title = title.to_owned();
        self.spawn_task(|weak| async move {
            let r = transport.set_title(&session, Some(&title)).await;
            let Some(e) = weak.upgrade() else { return };
            match r {
                Ok(()) => e.borrow().request_refresh(),
                Err(err) => eprintln!(
                    "nursery: cannot title {} on {}: {err:#}",
                    session.id, session.host
                ),
            }
        })
        .detach();
    }

    // -- Actions -------------------------------------------------------------

    fn set_notice(&mut self, level: &'static str, text: impl Into<String>) {
        self.notice = Some((level, text.into()));
    }

    /// Sets an error notice and returns it as an error.
    fn fail(&mut self, text: impl Into<String>) -> Result<(), String> {
        let text = text.into();
        self.set_notice("error", text.clone());
        Err(text)
    }

    /// Changes the filter and saves it when it changed.
    fn change_filter(
        &mut self,
        f: impl FnOnce(&mut Filter) -> Result<(), String>,
    ) -> Result<(), String> {
        let mut next = self.filter.clone();
        if let Err(e) = f(&mut next) {
            return self.fail(e);
        }
        if next == self.filter {
            return Ok(());
        }
        self.filter = next;
        self.save_state();
        Ok(())
    }

    fn save_state(&mut self) {
        let Some(StateFile {
            path,
            read_only: false,
        }) = &self.state_file
        else {
            return;
        };
        let state = DeckState {
            filter: self.filter.clone(),
            collapsed_hosts: self.collapsed_hosts.clone(),
            last_session: self.last_session.as_ref().map(|s| SavedSession {
                host: s.host.clone(),
                id: s.id.clone(),
            }),
        };
        let result = path
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| std::fs::write(path, state.to_json()));
        if let Err(e) = result {
            let text = format!("cannot save {}: {e}", path.display());
            self.set_notice("error", text);
        }
    }

    /// Switches the open session's view. Log and Screen exist for processes
    /// only; the Screen view polls screenshots while shown.
    fn set_view(&mut self, view: &str) -> Result<(), String> {
        let Some(conn) = &self.connection else {
            return self.fail("set_view: no session is open");
        };
        let is_process = conn.kind == SessionKind::Process;
        let view = match (view, is_process) {
            ("transcript", false) => View::Transcript,
            ("log", true) => View::Log,
            ("screen", true) => View::Screen,
            (v, _) => {
                let kind = conn.kind.as_str();
                return self.fail(format!("set_view: no `{v}` view for {kind} sessions"));
            }
        };
        self.view = view;
        let poll = view == View::Screen;
        let (Some(transport), Some(driver)) = (self.transport.clone(), self.driver.as_ref()) else {
            return Ok(());
        };
        if !poll {
            self.driver.as_mut().expect("driver").screen = None;
            return Ok(());
        }
        if driver.screen.is_some() {
            return Ok(());
        }
        let session = driver.session.clone();
        let screen = self.spawn_task(|weak| async move {
            loop {
                let r = transport.screenshot(&session).await;
                let failed = r.is_err();
                {
                    let Some(e) = weak.upgrade() else { return };
                    let mut e = e.borrow_mut();
                    match r {
                        Ok(screen) => {
                            e.screen = Some(screen);
                            e.screen_error = None;
                        }
                        Err(err) => e.screen_error = Some(format!("screenshot failed: {err:#}")),
                    }
                    e.mark();
                }
                let delay = if failed {
                    SCREEN_INTERVAL * 3
                } else {
                    SCREEN_INTERVAL
                };
                Timer::after(delay).await;
            }
        });
        self.driver.as_mut().expect("driver").screen = Some(screen);
        Ok(())
    }

    /// Starts `pi --mode rpc` on `host`, then opens it.
    fn new_session(&mut self, host: String, cwd: Option<String>, reply: Reply) {
        let Some(transport) = self.transport.clone() else {
            let r = self.fail("cannot start sessions here (no transport)");
            return self.done(reply, r.map(|()| json!({})));
        };
        if let Some(busy) = &self.busy {
            let r = self.fail(format!("busy: {busy}"));
            return self.done(reply, r.map(|()| json!({})));
        }
        let spec = sessions::new_session_spec(&host, cwd.as_deref());
        self.busy = Some(format!("starting pi on {host}…"));
        self.notice = None;
        self.mark();
        self.spawn_task(|weak| async move {
            let r = transport.run(&spec).await;
            let Some(e) = weak.upgrade() else { return };
            let mut e = e.borrow_mut();
            e.busy = None;
            let result = match r {
                Ok(s) => {
                    e.set_notice("info", format!("started {} on {}", s.id, s.host));
                    let started = json!({"host": s.host, "id": s.id});
                    // Started in namespace pi-rpc: a deck session.
                    e.open_session_as(s, SessionKind::Deck);
                    e.request_refresh();
                    Ok(json!({"session": started}))
                }
                Err(err) => e
                    .fail(format!("starting pi on {host} failed: {err:#}"))
                    .map(|()| json!({})),
            };
            e.done(reply, result);
        })
        .detach();
    }

    /// Kills `session` (`babysit kill`). Only ever runs from an explicit
    /// action. A session that is not a deck session needs a second,
    /// confirming Stop (no other action in between).
    fn stop_session(&mut self, session: SessionRef, reply: Reply) {
        let Some(transport) = self.transport.clone() else {
            let r = self.fail("cannot stop sessions here (no transport)");
            return self.done(reply, r.map(|()| json!({})));
        };
        if let Some(busy) = &self.busy {
            let r = self.fail(format!("busy: {busy}"));
            return self.done(reply, r.map(|()| json!({})));
        }
        let kind = self.kind_of(&session);
        if kind.is_read_only() && self.pending_stop.as_ref() != Some(&session) {
            self.set_notice(
                "error",
                format!(
                    "{} on {} is a {} session nursery did not start: click Confirm Stop to kill it",
                    session.id,
                    session.host,
                    kind.as_str()
                ),
            );
            self.pending_stop = Some(session);
            return self.done(reply, Ok(json!({"confirm": true})));
        }
        self.pending_stop = None;
        self.busy = Some(format!("stopping {} on {}…", session.id, session.host));
        self.notice = None;
        self.mark();
        self.spawn_task(|weak| async move {
            let r = transport.kill(&session).await;
            let Some(e) = weak.upgrade() else { return };
            let mut e = e.borrow_mut();
            e.busy = None;
            let result = match r {
                Ok(()) => {
                    e.set_notice(
                        "info",
                        format!("stopped {} on {}", session.id, session.host),
                    );
                    Ok(json!({}))
                }
                Err(err) => e
                    .fail(format!(
                        "stopping {} on {} failed: {err:#}",
                        session.id, session.host
                    ))
                    .map(|()| json!({})),
            };
            e.request_refresh();
            e.done(reply, result);
        })
        .detach();
    }

    // -- Data model ----------------------------------------------------------

    /// The data model `$`, without the client's `input`, `ui` and
    /// `deck.new_session`.
    fn data(&self) -> Value {
        let current = self.connection.as_ref().map(Connection::session_ref);
        let stop_pending = current.is_some() && self.pending_stop == current;
        let mut session = match &self.connection {
            Some(c) => c.to_value(self.transcript.streaming, self.view, stop_pending),
            None => json!({
                "open": false, "running": false, "connected": false, "live": false,
                "host_label": "", "kind_label": "", "show_transcript": false, "can_stop": false,
                "loading": false,
                "connecting": false, "reconnecting": false, "exited": false, "can_abort": false,
                "kind": "", "writable": false, "read_only": false, "is_process": false,
                "view": "transcript", "view_transcript": true, "view_log": false,
                "view_screen": false, "stop_pending": false, "stop_label": stop_label(false),
                "host": "", "id": "", "status": "none", "status_text": "", "offset": 0,
                "reconnect_offset": null, "exit_state": null, "exit_code": null, "error": null,
            }),
        };
        // The title comes from the list row; the label falls back to the id.
        let title = current.as_ref().and_then(|c| self.title_of(c));
        session["title"] = json!(title);
        session["label"] = json!(
            title
                .or(current.as_ref().map(|c| c.id.as_str()))
                .unwrap_or("")
        );
        // While a read-only backlog is replayed, the transcript and log
        // lists stay empty: filling them at every progress update showed the
        // history scrolling by from the start. They are filled once the
        // replay reaches the end.
        let loading = self
            .connection
            .as_ref()
            .is_some_and(|c| c.catch_up.is_some());
        let mut transcript = self.transcript.to_value();
        if loading {
            transcript["items"] = json!([]);
        } else if self.history_from.is_some()
            && let Some(items) = transcript["items"].as_array_mut()
        {
            // A read-only transcript that does not start at the beginning of
            // the output: a first row for the earlier part (loaded on
            // scrolling up).
            items.insert(
                0,
                json!({"key": "earlier", "kind": "earlier", "loading": self.loading_earlier.is_some()}),
            );
        }
        transcript["prepended"] = json!(self.prepended);
        let mut log = self.log.to_value();
        if loading {
            log["lines"] = json!([]);
        }
        let shown = self.filter.apply(&self.sessions);
        let filter = self
            .filter
            .to_value(&self.sessions, &self.hosts, shown.len());
        let mut screen = self
            .screen
            .as_ref()
            .map(Screen::to_value)
            .unwrap_or_else(|| json!({"text": "", "cols": 0, "rows": 0, "seq": null, "hash": null, "alternate": false}));
        screen["loaded"] = json!(self.screen.is_some());
        screen["error"] = json!(self.screen_error);
        let confirm_stop = self
            .pending_stop
            .as_ref()
            .map(|s| json!({"host": s.host, "id": s.id, "kind": self.kind_of(s).as_str()}));
        json!({
            "session": session,
            "current": transcript,
            "sessions": sessions::sidebar_items(
                &shown,
                &self.sidebar_hosts(),
                &self.collapsed_hosts,
                current.as_ref(),
                self.pending_stop.as_ref(),
            ),
            "filter": filter,
            "log": log,
            "screen": screen,
            "hosts": self.host_options(),
            "deck": {
                "list_error": self.list_error,
                "hosts_error": self.hosts_error,
                "list_loaded": self.list_loaded,
                "busy": self.busy,
                "notice": self.notice.as_ref().map(|(level, text)| json!({
                    "level": level,
                    "error": *level == "error",
                    "text": text,
                })),
                "confirm_stop": confirm_stop,
            },
        })
    }
}

/// The engine thread: serves requests until every handle is dropped.
fn run_thread(
    transport: SharedTransport,
    state_file: Option<StateFile>,
    mut rx: mpsc::UnboundedReceiver<Msg>,
) {
    let engine = Engine::new(Some(transport), state_file);
    let ex = engine.borrow().ex.clone();
    engine.borrow_mut().start();
    let serve = {
        let engine = engine.clone();
        async move {
            while let Some(msg) = rx.next().await {
                let mut e = engine.borrow_mut();
                match msg {
                    Msg::Request(request, tx) => e.handle(request, tx),
                    Msg::Subscribe(tx) => e.subscribe(tx),
                    #[cfg(test)]
                    Msg::With(f) => f(&mut e),
                }
            }
        }
    };
    async_io::block_on(ex.run(serve));
    // Ends the drivers (killing their attach and log processes) and pollers.
    let tasks = engine.borrow_mut().shutdown();
    drop(tasks);
}

/// Publishes changes, at most every [`PUBLISH_INTERVAL`].
async fn publisher(weak: Weak<RefCell<Engine>>, mut kick: mpsc::UnboundedReceiver<()>) {
    while kick.next().await.is_some() {
        while let Ok(()) = kick.try_recv() {}
        {
            let Some(e) = weak.upgrade() else { return };
            e.borrow_mut().publish();
        }
        Timer::after(PUBLISH_INTERVAL).await;
    }
}

/// Keeps the session list current with one `babysit events` stream per host
/// (local, then every host `babysit hosts` names, checked again every
/// minute). Changes are applied at most twice a second.
async fn watch_sessions(weak: Weak<RefCell<Engine>>, transport: SharedTransport) {
    let (tx, mut rx) = mpsc::unbounded::<(String, HostEvent)>();
    let mut watchers: HashMap<String, Task<()>> = HashMap::new();
    let mut state = HostSessions::default();
    let mut next_hosts = Instant::now();
    loop {
        if Instant::now() >= next_hosts {
            let hosts = transport.hosts().await.unwrap_or_default();
            let Some(e) = weak.upgrade() else { return };
            for host in std::iter::once("local".to_owned()).chain(hosts) {
                if watchers.contains_key(&host) {
                    continue;
                }
                let (t, tx, h) = (transport.clone(), tx.clone(), host.clone());
                let task = e
                    .borrow()
                    .ex
                    .spawn(async move { watch_host(&t, h, tx).await });
                watchers.insert(host, task);
            }
            next_hosts = Instant::now() + Duration::from_secs(60);
        }
        let timer = Timer::after(POLL_INTERVAL);
        let next = rx.next();
        futures::pin_mut!(timer, next);
        let mut changed = false;
        if let Either::Right((Some((host, ev)), _)) = select(timer, next).await {
            changed |= state.apply(&host, ev);
            // Take what else arrived, then wait a little so a burst of
            // changes is published once.
            Timer::after(Duration::from_millis(500)).await;
            while let Ok((host, ev)) = rx.try_recv() {
                changed |= state.apply(&host, ev);
            }
        }
        let error = (!state.errors.is_empty()).then(|| {
            state
                .errors
                .iter()
                .map(|(h, e)| format!("{}: {e}", sessions::host_label(h)))
                .collect::<Vec<_>>()
                .join("; ")
        });
        let Some(e) = weak.upgrade() else { return };
        let mut e = e.borrow_mut();
        let error_changed = error != e.list_error;
        if changed {
            e.list_error = error;
            e.set_sessions(Ok(state.rows()));
        } else if error_changed {
            e.list_error = error;
            e.mark();
        }
    }
}

#[cfg(test)]
mod tests;
