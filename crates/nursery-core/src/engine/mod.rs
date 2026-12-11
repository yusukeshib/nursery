//! The engine: every piece of state and behavior below the views. The
//! window (and `ui render --live`) is a client of it, through
//! [`EngineHandle`] and the [`protocol`].
//!
//! It owns the transport, the open session's driver and connection, the
//! transcript and its history (load earlier), the session list with its
//! host set and host watchers, the filter and the persisted state
//! (`state.json`),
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
//! How a session opens depends on its kind and liveness, both taken from
//! its list row (babysit's `status`; `babysit status` says `running` for a
//! dead session):
//! - `deck` (`pi --mode rpc` in namespace `pi-rpc`) that runs: attach, sync
//!   and full control;
//! - `deck` that does not run (exited, killed, dead), and `pi_rpc` (another
//!   `pi --mode rpc`): read-only transcript replayed from `babysit log`
//!   (with load earlier); the driver has no command channel at all;
//! - `process` (anything else, and sessions not in the list): read-only Log
//!   view, and a Screen view refreshed from `babysit screenshot` while shown.
//!
//! A session whose row says it no longer runs is never followed: its driver
//! is told ([`crate::sync::EndSignal`]) and reads only what is there. An
//! engine that only observes (`ui render --live`, [`Options::observe_only`])
//! opens every session read-only and refuses every action that would write
//! to, start, stop or rename a session.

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
use futures::channel::{mpsc, oneshot};
use futures::future::{Either, select};
use futures::{FutureExt as _, StreamExt as _};
use serde_json::{Value, json};

use crate::filter::{DeckState, Filter, SavedSession};
use crate::framing::Frame;
use crate::protocol::{Line, StreamingBehavior, command};
use crate::reducer::{NoticeLevel, Transcript, apply};
use crate::screen::Screen;
use crate::sessions::{self, POLL_INTERVAL, SessionKind, classify};
use crate::sync::{Command, ConnState, Update, exit_text, gap_source, line_source, run_session};
use crate::tail::{LogBuffer, TRANSCRIPT_STEP_BYTES, TailMode, fetch_earlier, run_tail};
use crate::transport::{
    SessionInfo, SessionRef, SessionState, SessionStatus, SharedTransport, Transport as _,
};
use crate::ui::DataUses;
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
/// A confirming Stop sooner than this after the first one is the second
/// click of a double-click on the same place, and is ignored. (Short in
/// tests.)
pub const CONFIRM_DELAY: Duration = if cfg!(test) {
    Duration::from_millis(150)
} else {
    Duration::from_millis(500)
};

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
    /// Opened with the deck driver (attached; commands can be written). A
    /// deck session that no longer runs is opened read-only (replayed).
    pub control: bool,
    pub state: ConnState,
    pub offset: u64,
    /// While replaying the backlog of a read-only session: the start of the
    /// replay and the output size when reading began. Cleared once the
    /// offset reaches the end; until then the view is not redrawn per batch.
    pub catch_up: Option<(u64, u64)>,
}

impl Connection {
    pub fn new(session: &SessionRef, kind: SessionKind, control: bool) -> Self {
        Self {
            host: session.host.clone(),
            id: session.id.clone(),
            kind,
            control,
            state: ConnState::Connecting,
            offset: 0,
            catch_up: None,
        }
    }
    /// A read-only transcript replayed from the session's output (with
    /// load earlier): `pi_rpc`, and `deck` sessions that do not run.
    fn replays(&self) -> bool {
        !self.control && self.kind != SessionKind::Process
    }
    fn is(&self, session: &SessionRef) -> bool {
        self.host == session.host && self.id == session.id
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
        // The kind nursery controls. Commands can be sent only while it is
        // `connected`: never to a deck session that no longer runs (it is
        // replayed read-only), so the composer shows why it is disabled.
        let writable = !self.kind.is_read_only();
        let connected = live && self.control;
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
            "connected": connected,
            "live": live,
            "connecting": status == "connecting",
            "loading": status == "loading",
            "reconnecting": status == "reconnecting",
            "exited": status == "exited",
            "can_abort": connected && streaming,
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

    /// Tells the engine which optional fields the client's definition reads
    /// (see [`Method::Uses`]), without waiting for the answer. Requests are
    /// served in order: a subscription made after this starts without the
    /// other fields.
    pub fn set_uses(&self, uses: DataUses) {
        drop(self.call(Method::Uses(uses)));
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
/// `connection` with `transcript`, and the session list `sessions`, with
/// the optional fields in `uses`.
pub fn render_data(
    connection: Connection,
    transcript: Transcript,
    sessions: Option<Vec<SessionInfo>>,
    uses: DataUses,
) -> Value {
    let engine = Engine::new(None, Options::default());
    let mut e = engine.borrow_mut();
    e.connection = Some(connection);
    e.transcript = transcript;
    e.uses = uses;
    if let Some(rows) = sessions {
        e.set_sessions(rows.into_iter().map(Arc::new).collect(), true);
    }
    e.data()
}

/// How an engine runs.
#[derive(Debug, Clone, Default)]
pub struct Options {
    /// Where the persisted state (filter, collapsed hosts, last session)
    /// is loaded from, and saved to unless it is read-only. `None`:
    /// defaults, not persisted.
    pub state: Option<StateFile>,
    /// Never write to or change a session (`ui render --live`): every
    /// session opens read-only (deck sessions are replayed), and commands,
    /// New, Stop and Rename are refused.
    pub observe_only: bool,
}

// -- Engine ------------------------------------------------------------------

/// The running driver of the open session.
struct Driver {
    session: SessionRef,
    /// `None` for read-only views: nothing can be written to them.
    commands: Option<mpsc::UnboundedSender<Command>>,
    /// Tells the driver that the session's row says it ended (taken once
    /// sent).
    end: Option<oneshot::Sender<SessionStatus>>,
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
    /// Shared with the host watchers' copy (see [`HostSessions::rows`]).
    sessions: Vec<Arc<SessionInfo>>,
    /// Changes whenever `sessions` does (see [`Self::changes`]).
    list_rev: u64,
    /// The optional fields of `$` the client's definition reads.
    uses: DataUses,
    /// Remote hosts from `babysit hosts`.
    hosts: Vec<String>,
    list_error: Option<String>,
    hosts_error: Option<String>,
    list_loaded: bool,
    busy: Option<String>,
    /// Result of the last session action: (`info` or `error`, text).
    notice: Option<(&'static str, String)>,
    pollers: Vec<Task<()>>,
    /// See [`Options::observe_only`].
    observe_only: bool,
    /// Session list filter, persisted to `state_file`.
    filter: Filter,
    /// `~/.config/nursery/state.json`; `None`: not persisted.
    state_file: Option<StateFile>,
    /// Hosts whose sidebar section is closed (persisted).
    collapsed_hosts: Vec<String>,
    /// A Stop of a read-only session waiting for its confirming call.
    pending_stop: Option<SessionRef>,
    /// When `pending_stop` was asked for (see [`CONFIRM_DELAY`]).
    pending_stop_at: Option<Instant>,
    /// A session to open once its list row tells its kind, and the number
    /// of the one timer that opens it anyway.
    pending_open: Option<(SessionRef, u64)>,
    pending_open_seq: u64,
    /// Deck sessions nursery has titled (or tried to) from a prompt.
    titled: HashSet<SessionRef>,
    /// The session opened last (persisted).
    last_session: Option<SessionRef>,
    /// `restore_session` waiting for the last session's list row.
    pending_restore: Option<SessionRef>,
    /// What a replayed transcript was built from, to rebuild it (notices
    /// and the session's end included) when earlier output is loaded.
    history: History,
    /// Where the read-only transcript's output starts, when it does not
    /// start at byte 0.
    history_from: Option<u64>,
    loading_earlier: Option<Task<()>>,
    /// How far the items of `$.current.items` moved down by loading earlier
    /// output since the session opened (`$.current.prepended`; negative
    /// when only the `earlier` row went): clients keep their scroll
    /// position with it.
    prepended: i64,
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
    /// What `published` was built from (see [`Self::changes`]).
    cache: PublishCache,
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
        Self::spawn_with(
            transport,
            Options {
                state,
                observe_only: false,
            },
        )
    }

    /// Starts an engine on its own thread with `options`.
    pub fn spawn_with(transport: SharedTransport, options: Options) -> EngineHandle {
        let (tx, rx) = mpsc::unbounded();
        std::thread::Builder::new()
            .name("nursery-engine".into())
            .spawn(move || run_thread(transport, options, rx))
            .expect("spawning the engine thread");
        EngineHandle {
            tx,
            next_id: Arc::new(AtomicU64::new(1)),
        }
    }

    fn new(transport: Option<SharedTransport>, options: Options) -> Rc<RefCell<Self>> {
        let Options {
            state: state_file,
            observe_only,
        } = options;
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
                list_rev: 0,
                uses: DataUses::ALL,
                hosts: Vec::new(),
                list_error: None,
                hosts_error: None,
                list_loaded: false,
                busy: None,
                notice: None,
                pollers: Vec::new(),
                observe_only,
                filter: state.filter,
                state_file,
                collapsed_hosts: state.collapsed_hosts,
                pending_stop: None,
                pending_stop_at: None,
                pending_open: None,
                pending_open_seq: 0,
                titled: HashSet::new(),
                last_session: state.last_session.map(|s| SessionRef::new(s.host, s.id)),
                pending_restore: None,
                history: History::default(),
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
                cache: PublishCache::default(),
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
            self.pollers = vec![self.spawn_task(|weak| watch_sessions(weak, t))];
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
        #[cfg(test)]
        let before = self.published.clone();
        let ops = self.changes();
        // Every engine test checks the patch against the full rebuild and
        // diff it replaces.
        #[cfg(test)]
        {
            let full = self.data();
            assert_eq!(self.published, full, "published data model");
            assert_eq!(ops, patch::diff(&before, &full), "patch");
        }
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
            Method::Uses(uses) => {
                self.uses = uses;
                self.done(reply, Ok(json!({})));
            }
            Method::Action(a) => self.action(a, reply),
        }
    }

    fn action(&mut self, action: Action, reply: Reply) {
        // Any other action cancels a Stop waiting for confirmation.
        if !matches!(action, Action::StopSession { .. }) && self.pending_stop.take().is_some() {
            self.pending_stop_at = None;
            self.notice = None;
        }
        if self.observe_only
            && matches!(
                action,
                Action::NewSession { .. }
                    | Action::StopSession { .. }
                    | Action::RenameSession { .. }
                    | Action::SendPrompt { .. }
                    | Action::Abort { .. }
                    | Action::SendRpc { .. }
            )
        {
            let r = self.fail("this engine only observes sessions: refused");
            return self.done(reply, r.map(|()| json!({})));
        }
        // Actions on the open session name it: the client may not know yet
        // that another one was opened.
        if let Some((host, id)) = action.open_session_target()
            && !self
                .connection
                .as_ref()
                .is_some_and(|c| c.host == host && c.id == id)
        {
            let open = match &self.connection {
                Some(c) => format!("{} on {} is open", c.id, c.host),
                None => "no session is open".to_owned(),
            };
            let r = self.fail(format!("{id} on {host} is not the open session ({open})"));
            return self.done(reply, r.map(|()| json!({})));
        }
        let result = match action {
            Action::SendPrompt { text, .. } => return self.send_prompt(&text, reply),
            Action::Abort { .. } => return self.send(command::abort(), reply),
            Action::SendRpc { rpc, .. } => return self.send(rpc, reply),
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
            Action::SetView { view, .. } => self.set_view(&view),
            Action::LoadEarlier { .. } => return self.load_earlier(reply),
        };
        self.done(reply, result.map(|()| json!({})));
    }

    // -- Session list --------------------------------------------------------

    /// The rows of every host (see [`watch_sessions`]). `loaded`: every
    /// known host has reported (`$.deck.list_loaded`, which stays set once
    /// it is).
    fn set_sessions(&mut self, rows: Vec<Arc<SessionInfo>>, loaded: bool) {
        let loaded = loaded || self.list_loaded;
        // Unchanged list (the usual case): nothing to publish. Rows shared
        // with the last list compare by pointer.
        if loaded == self.list_loaded && rows == self.sessions {
            return;
        }
        if rows != self.sessions {
            self.sessions = rows;
            self.list_rev += 1;
        }
        self.list_loaded = loaded;
        // Hosts report separately: a session waiting for its row opens once
        // the row is there.
        if let Some((s, _)) = &self.pending_open
            && self.is_listed(s)
        {
            let (s, _) = self.pending_open.take().expect("pending");
            self.open_session(s);
        }
        if let Some(s) = self.pending_restore.take() {
            if self.is_listed(&s) {
                self.open_session(s);
            } else {
                self.pending_restore = Some(s);
            }
        }
        self.follow_open_row();
        self.mark();
    }

    /// Keeps the open session in line with its row: a session opened before
    /// its row arrived reopens when the row gives another kind, and a
    /// driver still reading is told when the row says the session ended (a
    /// dead session's output never ends on its own).
    fn follow_open_row(&mut self) {
        let Some(conn) = &self.connection else { return };
        let session = conn.session_ref();
        let Some(row) = self.row(&session) else {
            return;
        };
        let kind = classify(row);
        let ended = row.ended_status();
        if kind != conn.kind {
            self.open_session_as(session, kind);
            return;
        }
        if let (Some(status), Some(driver)) = (ended, self.driver.as_mut())
            && let Some(end) = driver.end.take()
        {
            let _ = end.send(status);
        }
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

    fn row(&self, session: &SessionRef) -> Option<&SessionInfo> {
        self.sessions
            .iter()
            .find(|s| s.host == session.host && s.id == session.id)
            .map(|s| &**s)
    }

    fn is_listed(&self, session: &SessionRef) -> bool {
        self.row(session).is_some()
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
            .map(|s| classify(s))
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
        // One timer per open: asking again while it waits starts no other.
        // When the row arrives later with another kind, the session reopens
        // as that (see `follow_open_row`).
        if self.transport.is_some() && !self.is_listed(&session) {
            if self.pending_open.as_ref().map(|(s, _)| s) == Some(&session) {
                return;
            }
            self.pending_open_seq += 1;
            let seq = self.pending_open_seq;
            self.pending_open = Some((session.clone(), seq));
            self.spawn_task(|weak| async move {
                Timer::after(PENDING_OPEN_TIMEOUT).await;
                let Some(e) = weak.upgrade() else { return };
                let mut e = e.borrow_mut();
                if e.pending_open.as_ref().map(|(_, n)| *n) == Some(seq) {
                    e.pending_open = None;
                    let kind = e.kind_of(&session);
                    e.open_session_as(session, kind);
                    e.mark();
                }
            })
            .detach();
            return;
        }
        self.pending_open = None;
        let kind = self.kind_of(&session);
        self.open_session_as(session, kind);
    }

    /// Opens `session` as `kind`, replacing the open one: a deck session
    /// that runs (by its row) with the deck driver, anything else
    /// read-only. Opening the open session again only reconnects when its
    /// driver has stopped or it would now open as another kind.
    fn open_session_as(&mut self, session: SessionRef, kind: SessionKind) {
        // Liveness comes from the row (`babysit status` says running for a
        // dead session). A session without a row is taken as running.
        let ended = self.row(&session).and_then(SessionInfo::ended_status);
        let control = kind == SessionKind::Deck && ended.is_none() && !self.observe_only;
        // A deck session that ends while open keeps its driver (told by
        // `follow_open_row`) and its transcript.
        let same = self
            .connection
            .as_ref()
            .is_some_and(|c| c.is(&session) && c.kind == kind);
        if same
            && self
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
        self.history = History::default();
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
        self.connection = Some(Connection::new(&session, kind, control));
        let (up_tx, mut up_rx) = mpsc::unbounded();
        let target = session.clone();
        let done = Rc::new(Cell::new(false));
        let done_flag = done.clone();
        let (end_tx, end_rx) = oneshot::channel();
        // Known to have ended: the driver reads what is there and stops.
        let end = match ended {
            Some(status) => {
                let _ = end_tx.send(status);
                None
            }
            None => Some(end_tx),
        };
        let (commands, run) = if control {
            let (cmd_tx, cmd_rx) = mpsc::unbounded();
            let run = self.ex.spawn(async move {
                if let Err(e) = run_session(&transport, target, cmd_rx, end_rx, up_tx).await {
                    eprintln!("nursery: session driver: {e:#}");
                }
                done_flag.set(true);
            });
            (Some(cmd_tx), run)
        } else {
            let mode = if kind == SessionKind::Process {
                TailMode::Log
            } else {
                TailMode::Transcript
            };
            let run = self.ex.spawn(async move {
                if let Err(e) = run_tail(&transport, target, mode, end_rx, up_tx).await {
                    eprintln!("nursery: read-only driver: {e:#}");
                }
                done_flag.set(true);
            });
            (None, run)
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
            end,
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
        let replays = conn.replays();
        for u in &updates {
            match u {
                Update::Tail {
                    start,
                    output_bytes,
                } => {
                    conn.state = ConnState::Live;
                    conn.catch_up = (*output_bytes > *start).then_some((*start, *output_bytes));
                    if replays {
                        self.history_from = (*start > 0).then_some(*start);
                    }
                }
                Update::Frame { bytes, start } if replays => self.history.push_line(bytes, *start),
                Update::Notice { .. } | Update::State(_) if replays => {
                    self.history.push_other(self.transcript.source(), u.clone());
                }
                Update::Reset { .. } => conn.state = ConnState::Live,
                Update::Offset(o) => conn.offset = *o,
                Update::LogLine(text) => self.log.push(text.clone()),
                _ => {}
            }
            if let Update::State(s) = u {
                conn.state = s.clone();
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

    /// Rebuilds a replayed transcript with the lines of `frames` (the output
    /// from `from`) in front: the earlier lines, then every update it was
    /// built from, so notices and the session's end stay. Items keep their
    /// keys (they derive from the offsets of their lines), and
    /// `$.current.prepended` grows by exactly how far the items shown
    /// before moved in `$.current.items`.
    fn prepend_history(&mut self, frames: Vec<Frame>, from: u64) {
        // `$.current.items` had the `earlier` row first.
        let old_keys: Vec<u64> = self.transcript.items.iter().map(|i| i.key).collect();
        self.history.prepend(&frames);
        let mut t = Transcript::new();
        t.set_source(gap_source(from));
        self.history.replay(&mut t);
        self.history_from = (from > 0).then_some(from);
        let new_first = i64::from(self.history_from.is_some());
        let new_index: HashMap<u64, usize> = t
            .items
            .iter()
            .enumerate()
            .map(|(i, item)| (item.key, i))
            .collect();
        let row = |i: usize| i64::try_from(i).unwrap_or(i64::MAX);
        let shift = old_keys
            .iter()
            .enumerate()
            .find_map(|(i, k)| Some(row(*new_index.get(k)?) + new_first - (row(i) + 1)))
            .unwrap_or(row(t.items.len()) + new_first - (row(old_keys.len()) + 1));
        self.prepended += shift;
        self.transcript = t;
        self.mark();
    }

    /// Sends a pi command to the open (deck) session. The reply comes once
    /// the driver wrote it (or failed to). Refused, never queued, while the
    /// session is not live (connecting, reconnecting, exited) or read-only:
    /// nothing is ever written to a read-only session. A refusal or failure
    /// is shown as a transcript notice. An `extension_ui_response` marks its
    /// dialog as answered once written.
    fn send(&mut self, cmd: Value, reply: Reply) {
        let ty = cmd
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("command")
            .to_owned();
        let refused = match &self.connection {
            None => Some(format!("no session is open: {ty} not sent")),
            Some(c) if !c.control => Some(format!("read-only session: {ty} not sent")),
            Some(c) if !c.is_live() => {
                Some(format!("not connected ({}): {ty} not sent", c.status().1))
            }
            Some(_) => None,
        };
        let commands = self.driver.as_ref().and_then(|d| d.commands.clone());
        let (command, written) = Command::new(cmd.clone());
        let refused = refused.or_else(|| {
            let queued = commands.is_some_and(|tx| tx.unbounded_send(command).is_ok());
            (!queued).then(|| format!("not connected: {ty} not sent"))
        });
        if let Some(text) = refused {
            self.transcript
                .push_notice(NoticeLevel::Warning, text.clone());
            return self.done(reply, Err(text));
        }
        let session = self.current_ref();
        let prompt = (ty == "prompt")
            .then(|| {
                cmd.get("message")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .flatten();
        self.spawn_task(|weak| async move {
            let r = written
                .await
                .unwrap_or_else(|_| Err("not connected: not sent".into()));
            let Some(e) = weak.upgrade() else { return };
            let mut e = e.borrow_mut();
            // Another session was opened meanwhile: its transcript is not
            // this one's.
            let still_open = e.current_ref() == session;
            let result = match r {
                Ok(()) => {
                    if still_open
                        && ty == "extension_ui_response"
                        && let Some(id) = cmd.get("id").and_then(Value::as_str)
                    {
                        e.transcript.extension_ui_responded(id, &cmd);
                    }
                    if let (Some(text), Some(s)) = (prompt, session) {
                        e.title_from_prompt(s, &text);
                    }
                    Ok(json!({}))
                }
                Err(why) => {
                    let text = format!("{ty} not sent: {why}");
                    if still_open {
                        e.transcript.push_notice(NoticeLevel::Warning, text.clone());
                    }
                    Err(text)
                }
            };
            e.done(reply, result);
        })
        .detach();
    }

    /// Sends a prompt (a steer while pi streams). The reply comes once it
    /// is written; the client keeps the text until then, and on failure.
    fn send_prompt(&mut self, text: &str, reply: Reply) {
        if text.trim().is_empty() {
            return self.done(reply, Err("send_prompt: empty prompt".into()));
        }
        let behavior = self
            .transcript
            .streaming
            .then_some(StreamingBehavior::Steer);
        self.send(command::prompt(text, behavior), reply)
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
            // The new title comes with the host's next list event.
            let result = match r {
                Ok(()) => Ok(json!({})),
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
    /// prompt written to it (`babysit title`), once per session. Best
    /// effort: a babysit without titles (older than 0.22.0) just leaves it
    /// unnamed.
    fn title_from_prompt(&mut self, session: SessionRef, text: &str) {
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
        self.spawn_task(|_| async move {
            // The title comes with the host's next list event.
            if let Err(err) = transport.set_title(&session, Some(&title)).await {
                eprintln!(
                    "nursery: cannot title {} on {}: {err:#}",
                    session.id, session.host
                );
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
                    // `pi --mode rpc` in namespace pi-rpc: a deck session.
                    // Its row comes with the host's next list event.
                    e.open_session_as(s, SessionKind::Deck);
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
    /// confirming Stop (no other action in between), at least
    /// [`CONFIRM_DELAY`] after the first: a sooner one is the second click
    /// of a double-click, which lands on the confirming button, and is
    /// ignored (the Stop stays pending).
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
        if kind.is_read_only()
            && self.pending_stop.as_ref() == Some(&session)
            && self
                .pending_stop_at
                .is_some_and(|at| at.elapsed() < CONFIRM_DELAY)
        {
            return self.done(reply, Ok(json!({"confirm": true})));
        }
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
            self.pending_stop_at = Some(Instant::now());
            return self.done(reply, Ok(json!({"confirm": true})));
        }
        self.pending_stop = None;
        self.pending_stop_at = None;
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
            // The new state comes with the host's next list event.
            e.done(reply, result);
        })
        .detach();
    }

    // -- Data model ----------------------------------------------------------

    /// The data model `$`, without the client's `input`, `ui` and
    /// `deck.new_session`, built whole. Publishing builds only what changed
    /// ([`Self::changes`]); this is the reference it must equal.
    fn data(&self) -> Value {
        let mut shown = None;
        Value::Object(
            DATA_KEYS
                .iter()
                .map(|k| (k.to_string(), self.key_value(k, &mut shown)))
                .collect(),
        )
    }

    /// The top-level key `key` of `$` (one of [`DATA_KEYS`]); `shown`: the
    /// rows that pass the filter, computed once when needed.
    fn key_value<'a>(&'a self, key: &str, shown: &mut Option<Vec<&'a SessionInfo>>) -> Value {
        let rows = || self.filter.apply(&self.sessions);
        match key {
            "session" => self.session_value(),
            "current" => {
                let mut current = self.current_meta();
                current["items"] = Value::Array(
                    self.row_ids()
                        .iter()
                        .enumerate()
                        .map(|(i, id)| self.row_value(*id, i))
                        .collect(),
                );
                current
            }
            "sessions" => self.sessions_value(shown.get_or_insert_with(rows)),
            "filter" => self.filter_value(shown.get_or_insert_with(rows)),
            "log" => self.log_value(),
            "screen" => self.screen_value(),
            "hosts" => json!(self.host_options()),
            "deck" => self.deck_value(),
            other => unreachable!("`{other}` is not in DATA_KEYS"),
        }
    }

    /// The open session ref.
    fn current_ref(&self) -> Option<SessionRef> {
        self.connection.as_ref().map(Connection::session_ref)
    }

    /// While a read-only backlog is replayed, the transcript and log lists
    /// stay empty: filling them at every progress update showed the history
    /// scrolling by from the start. They are filled once the replay reaches
    /// the end.
    fn replaying(&self) -> bool {
        self.connection
            .as_ref()
            .is_some_and(|c| c.catch_up.is_some())
    }

    /// `$.session`.
    fn session_value(&self) -> Value {
        let current = self.current_ref();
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
        session
    }

    /// `$.current` with `items` set to `null` (see [`Self::row_ids`]).
    fn current_meta(&self) -> Value {
        let mut t = self.transcript.to_value_without_items();
        t["prepended"] = json!(self.prepended);
        t
    }

    /// The rows of `$.current.items`: none while replaying, else the items,
    /// after a first row for the earlier part when a read-only transcript
    /// does not start at the beginning of the output (loaded on scrolling
    /// up).
    fn row_ids(&self) -> Vec<RowId> {
        if self.replaying() {
            return Vec::new();
        }
        let earlier = self.history_from.map(|_| RowId::Earlier {
            loading: self.loading_earlier.is_some(),
        });
        earlier
            .into_iter()
            .chain(self.transcript.items.iter().map(|i| RowId::Item {
                key: i.key,
                rev: i.rev(),
            }))
            .collect()
    }

    /// Row `index` of `$.current.items`, whose id is `id`.
    fn row_value(&self, id: RowId, index: usize) -> Value {
        match id {
            RowId::Earlier { loading } => {
                json!({"key": "earlier", "kind": "earlier", "loading": loading})
            }
            RowId::Item { .. } => {
                let offset = usize::from(self.history_from.is_some());
                self.transcript.items[index - offset].to_value_with(self.uses)
            }
        }
    }

    /// `$.sessions`: the sidebar.
    fn sessions_value(&self, shown: &[&SessionInfo]) -> Value {
        Value::Array(sessions::sidebar_items(
            shown,
            &self.sidebar_hosts(),
            &self.collapsed_hosts,
            self.current_ref().as_ref(),
            self.pending_stop.as_ref(),
            self.uses.session_raw,
        ))
    }

    /// `$.filter`.
    fn filter_value(&self, shown: &[&SessionInfo]) -> Value {
        self.filter
            .to_value(&self.sessions, &self.hosts, shown.len())
    }

    /// `$.log`.
    fn log_value(&self) -> Value {
        let mut log = self.log.to_value();
        if self.replaying() {
            log["lines"] = json!([]);
        }
        log
    }

    /// `$.screen`.
    fn screen_value(&self) -> Value {
        let mut screen = self
            .screen
            .as_ref()
            .map(Screen::to_value)
            .unwrap_or_else(|| json!({"text": "", "cols": 0, "rows": 0, "seq": null, "hash": null, "alternate": false}));
        screen["loaded"] = json!(self.screen.is_some());
        screen["error"] = json!(self.screen_error);
        screen
    }

    /// `$.deck`.
    fn deck_value(&self) -> Value {
        let confirm_stop = self
            .pending_stop
            .as_ref()
            .map(|s| json!({"host": s.host, "id": s.id, "kind": self.kind_of(s).as_str()}));
        json!({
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
        })
    }

    /// The patch from `published` to the data model now, applied to
    /// `published`: the same ops as [`patch::diff`] of `published` and
    /// [`Self::data`], but built from what changed. The session list and
    /// filter are rebuilt only when the list, the filter, the hosts, the
    /// collapsed hosts, the open session or the fields in use changed; the
    /// log only when it changed; transcript items only when the reducer
    /// changed them (see [`crate::reducer::Item::rev`]). The other keys are
    /// small and are built and compared every time.
    fn changes(&mut self) -> Vec<Op> {
        let mut published = std::mem::take(&mut self.published);
        let mut cache = std::mem::take(&mut self.cache);
        let ops = self.changes_to(&mut published, &mut cache);
        self.published = published;
        self.cache = cache;
        ops
    }

    fn changes_to(&self, published: &mut Value, cache: &mut PublishCache) -> Vec<Op> {
        let Value::Object(top) = published else {
            unreachable!("the data model is an object")
        };
        if cache.uses != Some(self.uses) {
            // Other fields: every row is built again (and compared).
            let rows = top["current"]["items"].as_array().map_or(0, Vec::len);
            *cache = PublishCache {
                uses: Some(self.uses),
                rows: vec![None; rows],
                ..PublishCache::default()
            };
        }
        let list = ListInputs {
            list_rev: self.list_rev,
            filter: self.filter.clone(),
            hosts: self.hosts.clone(),
        };
        let sidebar = SidebarInputs {
            list: list.clone(),
            collapsed: self.collapsed_hosts.clone(),
            selected: self.current_ref(),
            stop_pending: self.pending_stop.clone(),
        };
        let log = (self.log.revision(), self.replaying());
        let mut shown = None;
        let mut ops = Vec::new();
        // In the order of `data()`'s keys, as the full diff has them.
        for (key, old) in top.iter_mut() {
            match key.as_str() {
                "current" => {
                    self.current_changes(old, &mut cache.rows, &mut ops);
                    continue;
                }
                "sessions" if cache.sidebar.as_ref() == Some(&sidebar) => continue,
                "filter" if cache.filter.as_ref() == Some(&list) => continue,
                "log" if cache.log == Some(log) => continue,
                _ => {}
            }
            let new = self.key_value(key, &mut shown);
            patch::diff_at(&format!("/{key}"), old, &new, &mut ops);
            *old = new;
        }
        cache.sidebar = Some(sidebar);
        cache.filter = Some(list);
        cache.log = Some(log);
        ops
    }

    /// The ops for `$.current` (an object holding a spliced list, see
    /// [`patch`]): every key but `items` is built and compared; `items`
    /// builds only the rows whose ids differ from `ids`.
    fn current_changes(&self, old: &mut Value, ids: &mut Vec<Option<RowId>>, ops: &mut Vec<Op>) {
        let (Value::Object(old), Value::Object(new)) = (old, self.current_meta()) else {
            unreachable!("`current` is an object")
        };
        let gone: Vec<String> = old
            .keys()
            .filter(|k| !new.contains_key(*k))
            .cloned()
            .collect();
        for (key, value) in new {
            let path = format!("/current/{key}");
            if key == "items" {
                let rows = old
                    .get_mut("items")
                    .and_then(Value::as_array_mut)
                    .expect("`current.items` is a list");
                let new_ids = self.row_ids();
                ops.extend(patch::splice_rows(&path, rows, ids, &new_ids, |i| {
                    self.row_value(new_ids[i], i)
                }));
                continue;
            }
            match old.get_mut(&key) {
                Some(o) => {
                    patch::diff_at(&path, o, &value, ops);
                    *o = value;
                }
                None => {
                    ops.push(Op::Set {
                        path,
                        value: value.clone(),
                    });
                    old.insert(key, value);
                }
            }
        }
        for key in gone {
            ops.push(Op::Remove {
                path: format!("/current/{key}"),
            });
            old.remove(&key);
        }
    }
}

/// The top-level keys of the data model, in order (see [`Engine::key_value`]).
const DATA_KEYS: [&str; 8] = [
    "session", "current", "sessions", "filter", "log", "screen", "hosts", "deck",
];

/// A row of `$.current.items`: rows with equal ids are equal (for the same
/// [`DataUses`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum RowId {
    /// The first row of a read-only transcript that does not start at the
    /// beginning of the output.
    Earlier { loading: bool },
    /// A transcript item at a revision.
    Item { key: u64, rev: u64 },
}

/// What `$.filter` is built from.
#[derive(Debug, Clone, PartialEq)]
struct ListInputs {
    /// [`Engine::list_rev`].
    list_rev: u64,
    filter: Filter,
    hosts: Vec<String>,
}

/// What `$.sessions` is built from (with [`DataUses::session_raw`]).
#[derive(Debug, Clone, PartialEq)]
struct SidebarInputs {
    list: ListInputs,
    collapsed: Vec<String>,
    selected: Option<SessionRef>,
    /// The session whose Stop waits for its confirmation.
    stop_pending: Option<SessionRef>,
}

/// What the published data model was built from (see [`Engine::changes`]).
/// `None`: build it again.
#[derive(Debug, Default)]
struct PublishCache {
    /// The optional fields the data model has.
    uses: Option<DataUses>,
    /// The id of each row of `$.current.items`.
    rows: Vec<Option<RowId>>,
    sidebar: Option<SidebarInputs>,
    filter: Option<ListInputs>,
    /// The log's revision, and whether its lines were left out.
    log: Option<((u64, u64), bool)>,
}

/// The engine thread: serves requests until every handle is dropped.
fn run_thread(transport: SharedTransport, options: Options, mut rx: mpsc::UnboundedReceiver<Msg>) {
    let engine = Engine::new(Some(transport), options);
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

/// What a replayed transcript was built from ([`Engine::history`]), in
/// order, to rebuild it with earlier output in front.
#[derive(Debug, Default)]
struct History {
    /// The lines as read, each followed by a LF (see [`history_lines`]):
    /// parsed again to rebuild. Raw bytes take a fraction of the memory of
    /// parsed lines (a quarter to a sixth).
    bytes: Vec<u8>,
    /// Where each line starts in the output (its items' keys derive from
    /// it).
    starts: Vec<u64>,
    /// The other updates (notices, connection states).
    others: Vec<HistoryOther>,
}

/// An update of [`History`] that is not a line.
#[derive(Debug)]
struct HistoryOther {
    /// Applied after this many lines.
    lines: usize,
    /// The transcript's key source when it was applied.
    source: u64,
    update: Update,
}

impl History {
    fn push_line(&mut self, bytes: &[u8], start: u64) {
        self.bytes.extend_from_slice(bytes);
        self.bytes.push(b'\n');
        self.starts.push(start);
    }

    fn push_other(&mut self, source: u64, update: Update) {
        self.others.push(HistoryOther {
            lines: self.starts.len(),
            source,
            update,
        });
    }

    /// Puts the lines of `frames` (earlier output) in front.
    fn prepend(&mut self, frames: &[Frame]) {
        let earlier: usize = frames.iter().map(|f| f.bytes.len() + 1).sum();
        let mut bytes = Vec::with_capacity(earlier + self.bytes.len());
        for f in frames {
            bytes.extend_from_slice(&f.bytes);
            bytes.push(b'\n');
        }
        bytes.append(&mut self.bytes);
        self.bytes = bytes;
        let mut starts: Vec<u64> = frames.iter().map(|f| f.start).collect();
        starts.append(&mut self.starts);
        self.starts = starts;
        for o in &mut self.others {
            o.lines += frames.len();
        }
    }

    /// Applies every update to `t`, in order, each with the key source it
    /// had.
    fn replay(&self, t: &mut Transcript) {
        let mut others = self.others.iter().peekable();
        let mut apply_others = |t: &mut Transcript, upto: usize| {
            while let Some(o) = others.next_if(|o| o.lines <= upto) {
                t.set_source(o.source);
                o.update.apply_to(t);
            }
        };
        for (i, (line, start)) in history_lines(&self.bytes).zip(&self.starts).enumerate() {
            apply_others(t, i);
            // As `Update::Frame` applies it.
            t.set_source(line_source(*start));
            apply(t, &Line::parse(line));
        }
        apply_others(t, usize::MAX);
    }
}

/// The lines of [`History::bytes`] (each is followed by a LF).
fn history_lines(history: &[u8]) -> impl Iterator<Item = &[u8]> {
    history
        .split_inclusive(|b| *b == b'\n')
        .map(|l| &l[..l.len() - 1])
}

/// How long changes of the session list are gathered before they are
/// applied, so a burst of them is published once. A host's first report is
/// applied at once. (Long in tests, to tell the two apart.)
const LIST_COALESCE: Duration = if cfg!(test) {
    Duration::from_secs(2)
} else {
    Duration::from_millis(500)
};
/// How often `babysit hosts` is read again once it has answered. (Short in
/// tests.)
const HOSTS_INTERVAL: Duration = if cfg!(test) {
    Duration::from_millis(200)
} else {
    Duration::from_secs(60)
};

/// What [`watch_sessions`] waits for.
enum WatchMsg {
    /// `babysit hosts` answered.
    Hosts(anyhow::Result<Vec<String>>),
    Event(String, HostEvent),
}

/// The host set, its watchers and what they reported.
struct Watch {
    transport: SharedTransport,
    tx: mpsc::UnboundedSender<(String, HostEvent)>,
    watchers: HashMap<String, Task<()>>,
    state: HostSessions,
    /// `local` and the hosts of `babysit hosts`, once it has answered (only
    /// `local` while it has only failed).
    known: Option<Vec<String>>,
    /// A `babysit hosts` result for `$.hosts` not given to the engine yet.
    hosts: Option<anyhow::Result<Vec<String>>>,
    changed: bool,
}

impl Watch {
    /// Follows `host`, unless it is followed already.
    fn watch(&mut self, ex: &LocalExecutor<'static>, host: &str) {
        if self.watchers.contains_key(host) {
            return;
        }
        let (t, tx, h) = (self.transport.clone(), self.tx.clone(), host.to_owned());
        let task = ex.spawn(async move { watch_host(&t, h, tx).await });
        self.watchers.insert(host.to_owned(), task);
    }

    /// Applies `msg`. Returns true when it should be published at once: a
    /// host's first report, or a change of the host set (or of whether it
    /// can be read).
    fn apply(&mut self, ex: &LocalExecutor<'static>, msg: WatchMsg) -> bool {
        match msg {
            WatchMsg::Hosts(Ok(hosts)) => {
                let mut known = vec!["local".to_owned()];
                for h in hosts {
                    if !known.contains(&h) {
                        known.push(h);
                    }
                }
                // Hosts that left the set take their watcher (and its
                // events process) and rows along.
                let gone: Vec<String> = self
                    .watchers
                    .keys()
                    .filter(|h| !known.contains(h))
                    .cloned()
                    .collect();
                for h in &gone {
                    self.watchers.remove(h);
                    self.changed |= self.state.remove_host(h);
                }
                for h in &known {
                    self.watch(ex, h);
                }
                let first = self.known.as_ref() != Some(&known);
                let recovered = matches!(self.hosts, Some(Err(_)));
                self.hosts = Some(Ok(known[1..].to_vec()));
                self.known = Some(known);
                first || recovered || !gone.is_empty()
            }
            WatchMsg::Hosts(Err(e)) => {
                // The last host set stays (at first only `local`).
                let first = self.known.is_none();
                self.known.get_or_insert_with(|| vec!["local".to_owned()]);
                self.hosts = Some(Err(e));
                first
            }
            // Late events of a watcher that was removed.
            WatchMsg::Event(host, _) if !self.watchers.contains_key(&host) => false,
            WatchMsg::Event(host, ev) => {
                let first = !self.state.reported(&host);
                self.changed |= self.state.apply(&host, ev);
                first
            }
        }
    }

    /// Every known host has reported (its snapshot, or an error).
    fn loaded(&self) -> bool {
        self.known
            .as_ref()
            .is_some_and(|k| k.iter().all(|h| self.state.reported(h)))
    }
}

/// Keeps the session list current: the one owner of the host set. It
/// follows `local` from the start, reads `babysit hosts` (every
/// [`HOSTS_INTERVAL`] once it answers, every [`POLL_INTERVAL`] until then)
/// and keeps one watcher per host ([`watch_host`]: `babysit events`, or
/// polling where a host has none), adding and removing watchers, rows and
/// `$.hosts` as hosts come and go. A host's first report and host set
/// changes are published at once; later changes are gathered for
/// [`LIST_COALESCE`]. The list is loaded once every known host has
/// reported.
async fn watch_sessions(weak: Weak<RefCell<Engine>>, transport: SharedTransport) {
    let (tx, rx) = mpsc::unbounded::<(String, HostEvent)>();
    let (hosts_tx, hosts_rx) = mpsc::unbounded::<anyhow::Result<Vec<String>>>();
    let mut w = Watch {
        transport: transport.clone(),
        tx,
        watchers: HashMap::new(),
        state: HostSessions::default(),
        known: None,
        hosts: None,
        changed: false,
    };
    let ex = match weak.upgrade() {
        Some(e) => e.borrow().ex.clone(),
        None => return,
    };
    w.watch(&ex, "local");
    // A slow `hosts` call does not hold up the host events.
    let _hosts = ex.spawn(async move {
        loop {
            let r = transport.hosts().await;
            let ok = r.is_ok();
            if hosts_tx.unbounded_send(r).is_err() {
                return;
            }
            Timer::after(if ok { HOSTS_INTERVAL } else { POLL_INTERVAL }).await;
        }
    });
    drop(ex);
    let mut msgs = futures::stream::select(
        rx.map(|(host, ev)| WatchMsg::Event(host, ev)),
        hosts_rx.map(WatchMsg::Hosts),
    );
    let mut loaded = false;
    loop {
        let Some(msg) = msgs.next().await else { return };
        let Some(ex) = weak.upgrade().map(|e| e.borrow().ex.clone()) else {
            return;
        };
        if !w.apply(&ex, msg) {
            // Gather later changes, unless a host reports first meanwhile.
            let timer = Timer::after(LIST_COALESCE);
            futures::pin_mut!(timer);
            loop {
                match select(timer.as_mut(), msgs.next()).await {
                    Either::Left(_) => break,
                    Either::Right((None, _)) => return,
                    Either::Right((Some(msg), _)) => {
                        if w.apply(&ex, msg) {
                            break;
                        }
                    }
                }
            }
        }
        // What else has arrived.
        while let Some(Some(msg)) = msgs.next().now_or_never() {
            w.apply(&ex, msg);
        }
        drop(ex);
        let state = &w.state;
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
        if let Some(r) = w.hosts.take() {
            e.set_hosts(r);
        }
        if error != e.list_error {
            e.list_error = error;
            e.mark();
        }
        let now_loaded = w.loaded();
        if std::mem::take(&mut w.changed) || now_loaded != loaded {
            e.set_sessions(state.rows(), now_loaded);
        }
        loaded = now_loaded;
    }
}

#[cfg(test)]
mod tests;
