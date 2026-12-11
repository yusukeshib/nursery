//! The deck window: session list, the open session, actions and the data
//! model the definition binds to.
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

use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use futures::StreamExt as _;
use futures::channel::mpsc::{self, UnboundedSender};
use futures::future::{Either, select};
use gpui_kit::component::input::{InputEvent, TextareaState};
use gpui_kit::component::select::{SelectEvent, SelectState};
use gpui_kit::*;
use nursery_core::filter::{DeckState, Filter};
use nursery_core::framing::Frame;
use nursery_core::protocol::{Line, StreamingBehavior, command};
use nursery_core::reducer::{NoticeLevel, Transcript, apply};
use nursery_core::screen::Screen;
use nursery_core::sessions::{self, POLL_INTERVAL, SessionKind, classify};
use nursery_core::sync::{ConnState, Update, exit_text, run_session};
use nursery_core::tail::{LogBuffer, TRANSCRIPT_STEP_BYTES, TailMode, fetch_earlier, run_tail};
use nursery_core::transport::{
    SessionInfo, SessionRef, SessionState, SharedTransport, Transport as _,
};
use nursery_core::ui::action::{self, Action};
use nursery_core::ui::path::{self, Scope};
use nursery_core::ui::{
    ActionSpec, Definition, Issue, Node, NodeKind, SelectProps, TextareaProps, TextareaVariant,
};
use nursery_core::watch::{HostEvent, HostSessions, watch_host};
use serde_json::{Value, json};

use crate::interpret::{Env, render_node};
use crate::style::{self, Accent, Palette, UI_FONT};

actions!(
    nursery,
    [
        /// Open the new-session sheet (⌘N) for the open session's host.
        NewSessionSheet,
        /// Close the sheet (Esc).
        Dismiss,
        /// Abort the run of the open session (⌘.).
        AbortRun,
        /// Focus the sidebar filter (⌘F).
        FocusFilter,
    ]
);

/// Key bindings of the deck window.
pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("cmd-n", NewSessionSheet, None),
        KeyBinding::new("escape", Dismiss, None),
        KeyBinding::new("cmd-.", AbortRun, None),
        KeyBinding::new("cmd-f", FocusFilter, None),
    ]);
}

/// State of a `select` node: its options are strings.
pub type OptionSelect = SelectState<Vec<String>>;

/// How often the Screen view takes a screenshot.
const SCREEN_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);

/// The open session's view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    Transcript,
    Log,
    Screen,
}

impl View {
    fn as_str(self) -> &'static str {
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
    fn session_ref(&self) -> SessionRef {
        SessionRef::new(self.host.clone(), self.id.clone())
    }
    /// Synced and attached (deck) or reading (read-only kinds).
    pub fn is_live(&self) -> bool {
        self.state == ConnState::Live
    }
    /// `$.session` for bindings.
    fn to_value(&self, streaming: bool, view: View, stop_pending: bool) -> Value {
        let (status, text) = match &self.state {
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
        };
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

/// The running driver of the open session.
struct Driver {
    session: SessionRef,
    /// `None` for read-only kinds: nothing can be written to them.
    commands: Option<UnboundedSender<Value>>,
    /// Set when `run_session` has returned (session exited, or an error).
    done: Arc<AtomicBool>,
    /// `run_session` on the background executor.
    run: Task<()>,
    /// Applies the driver's updates to the view.
    pump: Task<()>,
    /// Screenshot poller while a process's Screen view is shown.
    screen: Option<Task<()>>,
}

pub struct DeckView {
    definition: Rc<Definition>,
    ui_errors: Vec<Issue>,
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
    refresh: Option<UnboundedSender<()>>,
    data: Rc<Value>,
    inputs: Rc<HashMap<String, Entity<TextareaState>>>,
    selects: Rc<HashMap<String, Entity<OptionSelect>>>,
    select_options: HashMap<String, Vec<String>>,
    lists: HashMap<String, ListEntry>,
    /// Collapsibles the user toggled (element id → open), for the open
    /// session.
    expanded: Rc<HashMap<SharedString, bool>>,
    focus_pending: bool,
    /// Last progress redraw while replaying a read-only backlog.
    last_progress: Option<std::time::Instant>,
    title: String,
    pollers: Vec<Task<()>>,
    /// Session list filter, persisted to `state_path`.
    filter: Filter,
    /// `~/.config/nursery/state.json`; `None`: not persisted.
    state_path: Option<PathBuf>,
    /// A Stop of a read-only session waiting for its confirming click.
    pending_stop: Option<SessionRef>,
    /// A session to open once the first list tells its kind.
    pending_open: Option<SessionRef>,
    /// Lines a read-only transcript was built from (to rebuild it when
    /// earlier output is loaded).
    history: Vec<Line>,
    /// Where the read-only transcript's output starts, when it does not
    /// start at byte 0.
    history_from: Option<u64>,
    loading_earlier: Option<Task<()>>,
    /// Hosts whose sidebar section is closed (persisted).
    collapsed_hosts: Vec<String>,
    /// The host the new-session sheet starts a session on, while it is open.
    new_session_host: Option<String>,
    accent: Accent,
    focus_handle: FocusHandle,
    view: View,
    log: LogBuffer,
    screen: Option<Screen>,
    screen_error: Option<String>,
    _subscriptions: Vec<Subscription>,
}

struct ListEntry {
    state: ListState,
    follow_tail: bool,
    items: Rc<Vec<Value>>,
}

impl DeckView {
    /// A deck window. With a transport it polls the session list. The
    /// filter is loaded from and saved to `state_path`.
    pub fn new(
        definition: Definition,
        transport: Option<SharedTransport>,
        state_path: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (state, state_error) = match &state_path {
            None => (DeckState::default(), None),
            Some(p) => match std::fs::read_to_string(p) {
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
        let accent = Accent::from_system();
        style::load_fonts(cx);
        style::apply_appearance(accent, window, cx);
        let appearance = cx.observe_window_appearance(window, |v: &mut Self, window, cx| {
            style::apply_appearance(v.accent, window, cx);
            cx.notify();
        });
        let activation = cx.observe_window_activation(window, |_: &mut Self, _, cx| cx.notify());
        let mut view = Self {
            definition: Rc::new(definition),
            ui_errors: Vec::new(),
            transport: transport.clone(),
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
            data: Rc::new(Value::Null),
            inputs: Rc::new(HashMap::new()),
            selects: Rc::new(HashMap::new()),
            select_options: HashMap::new(),
            lists: HashMap::new(),
            expanded: Rc::new(HashMap::new()),
            focus_pending: true,
            last_progress: None,
            title: String::new(),
            pollers: Vec::new(),
            filter: state.filter,
            state_path,
            pending_stop: None,
            pending_open: None,
            history: Vec::new(),
            history_from: None,
            loading_earlier: None,
            collapsed_hosts: state.collapsed_hosts,
            new_session_host: None,
            accent,
            focus_handle: cx.focus_handle(),
            view: View::Transcript,
            log: LogBuffer::default(),
            screen: None,
            screen_error: None,
            _subscriptions: vec![appearance, activation],
        };
        if let Some(e) = state_error {
            view.set_notice("error", e);
        }
        // Data first: textareas take their initial `value` from it.
        view.refresh_data();
        view.sync_widgets(window, cx);
        view.refresh_data();
        if let Some(t) = transport {
            view.start_polling(t, cx);
        }
        view
    }

    #[cfg(test)]
    pub fn data(&self) -> &Value {
        &self.data
    }

    #[cfg(test)]
    pub fn driver_session(&self) -> Option<&SessionRef> {
        self.driver.as_ref().map(|d| &d.session)
    }

    #[cfg(test)]
    pub fn list_item_count(&self, id: &str) -> usize {
        self.lists[id].state.item_count()
    }

    /// Shows a transcript without a driver (`ui render`).
    pub fn show_transcript(
        &mut self,
        connection: Connection,
        transcript: Transcript,
        cx: &mut Context<Self>,
    ) {
        self.connection = Some(connection);
        self.transcript = transcript;
        self.finish(cx);
    }

    /// Replaces the definition (hot reload). Widget state is kept by node id.
    pub fn set_definition(
        &mut self,
        definition: Definition,
        errors: Vec<Issue>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.definition = Rc::new(definition);
        self.ui_errors = errors;
        self.sync_widgets(window, cx);
        self.finish(cx);
    }

    /// Keeps the last good definition and shows the errors.
    pub fn set_ui_errors(&mut self, errors: Vec<Issue>, cx: &mut Context<Self>) {
        self.ui_errors = errors;
        self.finish(cx);
    }

    // -- Session list -------------------------------------------------------

    /// Polls the session list every [`POLL_INTERVAL`] (or sooner after
    /// [`Self::request_refresh`]), and the hosts until they load once. The
    /// two are independent, so a slow or failing `hosts` call does not delay
    /// the list.
    fn start_polling(&mut self, transport: SharedTransport, cx: &mut Context<Self>) {
        let (tx, mut rx) = mpsc::unbounded::<()>();
        self.refresh = Some(tx);
        let t = transport.clone();
        let hosts = cx.spawn(async move |this, cx| {
            loop {
                let t = t.clone();
                let r = cx.background_spawn(async move { t.hosts().await }).await;
                let loaded = r.is_ok();
                if this.update(cx, |v, cx| v.set_hosts(r, cx)).is_err() || loaded {
                    return;
                }
                cx.background_executor().timer(POLL_INTERVAL).await;
            }
        });
        // `babysit events` per host when the transport has it; else polling.
        if let Ok(probe) = transport.events("local") {
            drop(probe);
            self.pollers = vec![hosts, self.watch_sessions(transport, cx)];
            return;
        }
        let list = cx.spawn(async move |this, cx| {
            loop {
                let t = transport.clone();
                let r = cx.background_spawn(async move { t.list().await }).await;
                let ok = r.is_ok();
                let updated = this.update(cx, |v, cx| {
                    if ok {
                        v.list_error = None;
                    }
                    v.set_sessions(r, cx)
                });
                if updated.is_err() {
                    return;
                }
                let timer = cx.background_executor().timer(POLL_INTERVAL);
                let next = rx.next();
                futures::pin_mut!(timer, next);
                if let Either::Right((None, _)) = select(timer, next).await {
                    return;
                }
                // Coalesce refresh requests made meanwhile.
                while rx.try_recv().is_ok() {}
            }
        });
        self.pollers = vec![hosts, list];
    }

    /// Keeps the session list current with one `babysit events` stream per
    /// host (local, then every host `babysit hosts` names, checked again
    /// every minute). Changes are applied at most twice a second.
    fn watch_sessions(&mut self, transport: SharedTransport, cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            let (tx, mut rx) = mpsc::unbounded::<(String, HostEvent)>();
            let mut watchers: HashMap<String, Task<()>> = HashMap::new();
            let mut state = HostSessions::default();
            let mut next_hosts = std::time::Instant::now();
            loop {
                if std::time::Instant::now() >= next_hosts {
                    let t = transport.clone();
                    let hosts = cx
                        .background_spawn(async move { t.hosts().await })
                        .await
                        .unwrap_or_default();
                    for host in std::iter::once("local".to_owned()).chain(hosts) {
                        if watchers.contains_key(&host) {
                            continue;
                        }
                        let (t, tx, h) = (transport.clone(), tx.clone(), host.clone());
                        watchers.insert(
                            host,
                            cx.background_spawn(async move { watch_host(&t, h, tx).await }),
                        );
                    }
                    next_hosts = std::time::Instant::now() + std::time::Duration::from_secs(60);
                }
                let timer = cx.background_executor().timer(POLL_INTERVAL);
                let next = rx.next();
                futures::pin_mut!(timer, next);
                let mut changed = false;
                if let Either::Right((Some((host, e)), _)) = select(timer, next).await {
                    changed |= state.apply(&host, e);
                    // Take what else arrived, then wait a little so a burst
                    // of changes is drawn once.
                    cx.background_executor()
                        .timer(std::time::Duration::from_millis(500))
                        .await;
                    while let Ok((host, e)) = rx.try_recv() {
                        changed |= state.apply(&host, e);
                    }
                }
                let errors = state.errors.clone();
                let rows = changed.then(|| state.rows());
                let alive = this.update(cx, |v, cx| {
                    let error = (!errors.is_empty()).then(|| {
                        errors
                            .iter()
                            .map(|(h, e)| format!("{}: {e}", sessions::host_label(h)))
                            .collect::<Vec<_>>()
                            .join("; ")
                    });
                    let error_changed = error != v.list_error;
                    match rows {
                        Some(rows) => {
                            v.list_error = error;
                            v.set_sessions(Ok(rows), cx);
                        }
                        None if error_changed => {
                            v.list_error = error;
                            v.finish(cx);
                        }
                        None => {}
                    }
                });
                if alive.is_err() {
                    return;
                }
            }
        })
    }

    /// Polls the session list now.
    fn request_refresh(&self) {
        if let Some(tx) = &self.refresh {
            let _ = tx.unbounded_send(());
        }
    }

    pub fn set_sessions(
        &mut self,
        result: anyhow::Result<Vec<SessionInfo>>,
        cx: &mut Context<Self>,
    ) {
        match result {
            // Unchanged list (the usual case): nothing to redraw. Rebuilding
            // the view for thousands of rows every poll kept the UI thread
            // busy.
            Ok(rows)
                if self.list_loaded
                    && self.list_error.is_none()
                    && self.pending_open.is_none()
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
        if let Some(s) = self.pending_open.take() {
            self.open_session(s, cx);
        }
        self.finish(cx);
    }

    /// Opens `session` with its kind from the session list, waiting for the
    /// first list if it has not arrived yet (`--session` at startup).
    pub fn open_when_listed(&mut self, session: SessionRef, cx: &mut Context<Self>) {
        if self.list_loaded || self.transport.is_none() {
            self.open_session(session, cx);
        } else {
            self.pending_open = Some(session);
        }
    }

    fn set_hosts(&mut self, result: anyhow::Result<Vec<String>>, cx: &mut Context<Self>) {
        match result {
            Ok(hosts) => {
                self.hosts = hosts;
                self.hosts_error = None;
            }
            Err(e) => self.hosts_error = Some(format!("babysit hosts failed: {e:#}")),
        }
        self.finish(cx);
    }

    /// `local`, then the remote hosts.
    fn host_options(&self) -> Vec<String> {
        let mut out = vec!["local".to_owned()];
        out.extend(self.hosts.iter().filter(|h| *h != "local").cloned());
        out
    }

    // -- The open session ---------------------------------------------------

    /// The kind of `session` from its list row. Sessions not in the list are
    /// treated as processes (read-only), so nursery never writes to a
    /// session it cannot classify.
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

    /// Opens `session` with the kind of its list row (see [`Self::kind_of`]).
    pub fn open_session(&mut self, session: SessionRef, cx: &mut Context<Self>) {
        let kind = self.kind_of(&session);
        self.open_session_as(session, kind, cx);
    }

    /// Opens `session` as `kind`, replacing the open one. Opening the open
    /// session again only reconnects when its driver has stopped.
    pub fn open_session_as(
        &mut self,
        session: SessionRef,
        kind: SessionKind,
        cx: &mut Context<Self>,
    ) {
        if self
            .driver
            .as_ref()
            .is_some_and(|d| d.session == session && !d.done.load(Ordering::SeqCst))
        {
            return;
        }
        self.close_session();
        let Some(transport) = self.transport.clone() else {
            self.set_notice("error", "cannot open sessions here (no transport)");
            return self.finish(cx);
        };
        self.transcript = Transcript::new();
        self.history = Vec::new();
        self.history_from = None;
        self.loading_earlier = None;
        self.log = LogBuffer::default();
        self.screen = None;
        self.screen_error = None;
        self.view = match kind {
            SessionKind::Process => View::Log,
            _ => View::Transcript,
        };
        self.expanded = Rc::new(HashMap::new());
        self.connection = Some(Connection::new(&session, kind));
        let (up_tx, mut up_rx) = mpsc::unbounded();
        let target = session.clone();
        let done = Arc::new(AtomicBool::new(false));
        let done_flag = done.clone();
        // The drivers are runtime-agnostic (async-process / async-io): they
        // run on GPUI's background executor, no tokio.
        let (commands, run) = match kind {
            SessionKind::Deck => {
                let (cmd_tx, cmd_rx) = mpsc::unbounded();
                let run = cx.background_spawn(async move {
                    if let Err(e) = run_session(&transport, target, cmd_rx, up_tx).await {
                        eprintln!("nursery: session driver: {e:#}");
                    }
                    done_flag.store(true, Ordering::SeqCst);
                });
                (Some(cmd_tx), run)
            }
            SessionKind::PiRpc | SessionKind::Process => {
                let mode = if kind == SessionKind::PiRpc {
                    TailMode::Transcript
                } else {
                    TailMode::Log
                };
                let run = cx.background_spawn(async move {
                    if let Err(e) = run_tail(&transport, target, mode, up_tx).await {
                        eprintln!("nursery: read-only driver: {e:#}");
                    }
                    done_flag.store(true, Ordering::SeqCst);
                });
                (None, run)
            }
        };
        let pump = cx.spawn(async move |this, cx| {
            while let Some(u) = up_rx.next().await {
                // Apply everything available as one batch.
                let mut batch = vec![u];
                while let Ok(u) = up_rx.try_recv() {
                    batch.push(u);
                }
                if this.update(cx, |v, cx| v.apply_updates(batch, cx)).is_err() {
                    break;
                }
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
        self.focus_pending = true;
        self.finish(cx);
    }

    /// Ends the open session's driver. The session keeps running.
    fn close_session(&mut self) {
        if let Some(Driver {
            commands,
            run,
            pump,
            screen,
            ..
        }) = self.driver.take()
        {
            drop(screen);
            // Closing the command channel makes `run_session` return; dropping
            // its task also cancels it while it waits elsewhere (status,
            // reconnect delay). Either way the attachment is dropped, which
            // kills the attach process. The pump goes too, so late updates of
            // the old session never reach the new transcript.
            drop(commands);
            drop(run);
            drop(pump);
        }
    }

    /// Applies a batch of session updates.
    pub fn apply_updates(&mut self, updates: Vec<Update>, cx: &mut Context<Self>) {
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
        // Replaying the backlog: rebuilding the view per batch made the
        // transcript scroll through the whole history for seconds and kept
        // the UI busy. Redraw only a progress status (throttled) until the
        // offset reaches the output size at open, then render once.
        if let Some((_, end)) = conn.catch_up {
            let exited = updates.iter().any(|u| {
                matches!(
                    u,
                    Update::State(ConnState::Exited(_)) | Update::State(ConnState::Error(_))
                )
            });
            if conn.offset < end && !exited {
                let now = std::time::Instant::now();
                if self
                    .last_progress
                    .is_none_or(|t| now.duration_since(t) >= std::time::Duration::from_millis(500))
                {
                    self.last_progress = Some(now);
                    self.finish(cx);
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
        self.finish(cx);
    }

    /// Reads the output before what a read-only transcript shows (one
    /// [`TRANSCRIPT_STEP_BYTES`] step) and rebuilds the transcript with it,
    /// keeping the scroll position. Runs when the transcript is scrolled to
    /// the top.
    pub fn load_earlier(&mut self, cx: &mut Context<Self>) {
        let (Some(until), None, Some(transport), Some(conn)) = (
            self.history_from,
            self.loading_earlier.as_ref(),
            self.transport.clone(),
            self.connection.as_ref(),
        ) else {
            return;
        };
        if conn.catch_up.is_some() {
            return;
        }
        let session = conn.session_ref();
        let from = until.saturating_sub(TRANSCRIPT_STEP_BYTES);
        self.loading_earlier = Some(cx.spawn(async move |this, cx| {
            let target = session.clone();
            let r = cx
                .background_spawn(
                    async move { fetch_earlier(&transport, &target, from, until).await },
                )
                .await;
            let _ = this.update(cx, |v, cx| {
                v.loading_earlier = None;
                // Another session was opened meanwhile.
                if v.connection.as_ref().map(Connection::session_ref) != Some(session)
                    || v.history_from != Some(until)
                {
                    return;
                }
                match r {
                    Ok(frames) => v.prepend_history(frames, from, cx),
                    Err(e) => {
                        v.set_notice("error", format!("loading earlier output failed: {e:#}"));
                        v.finish(cx);
                    }
                }
            });
        }));
        self.finish(cx);
    }

    fn prepend_history(&mut self, frames: Vec<Frame>, from: u64, cx: &mut Context<Self>) {
        let old_count = self.transcript.items.len();
        let mut lines: Vec<Line> = frames.iter().map(|f| Line::parse(&f.bytes)).collect();
        lines.append(&mut self.history);
        let mut t = Transcript::new();
        for l in &lines {
            apply(&mut t, l);
        }
        self.history = lines;
        self.history_from = (from > 0).then_some(from);
        let added = t.items.len().saturating_sub(old_count);
        self.transcript = t;
        let top = self
            .lists
            .get("transcript")
            .map(|e| e.state.logical_scroll_top());
        self.finish(cx);
        // Keep showing what was shown: the old items moved down by the
        // added ones (the `earlier` marker row stays first).
        if let (Some(top), Some(entry)) = (top, self.lists.get("transcript")) {
            entry.state.scroll_to(ListOffset {
                item_ix: top.item_ix + added,
                offset_in_item: top.offset_in_item,
            });
        }
    }

    /// Sends a pi command through the open session's driver. While it
    /// reconnects, commands wait and go out once attached again. An
    /// `extension_ui_response` marks its dialog as answered.
    fn send(&mut self, cmd: Value) -> bool {
        let ty = cmd.get("type").and_then(Value::as_str).unwrap_or("command");
        let commands = match &self.driver {
            Some(d) => match &d.commands {
                Some(c) => Some(c),
                None => {
                    self.transcript.push_notice(
                        NoticeLevel::Warning,
                        format!("read-only session: {ty} not sent"),
                    );
                    return false;
                }
            },
            None => None,
        };
        let sent = commands.is_some_and(|c| c.unbounded_send(cmd.clone()).is_ok());
        if !sent {
            self.transcript.push_notice(
                NoticeLevel::Warning,
                format!("not connected: {ty} not sent"),
            );
            return false;
        }
        if cmd.get("type").and_then(Value::as_str) == Some("extension_ui_response")
            && let Some(id) = cmd.get("id").and_then(Value::as_str)
        {
            self.transcript.extension_ui_responded(id, &cmd);
        }
        true
    }

    /// Opens or closes a collapsible (`key` is its element id) and remeasures
    /// its list item.
    pub fn set_expanded(
        &mut self,
        key: SharedString,
        open: bool,
        list_item: Option<(SharedString, usize)>,
        cx: &mut Context<Self>,
    ) {
        Rc::make_mut(&mut self.expanded).insert(key, open);
        if let Some((list, ix)) = list_item
            && let Some(entry) = self.lists.get(list.as_ref())
            && ix < entry.state.item_count()
        {
            entry.state.remeasure_items(ix..ix + 1);
        }
        cx.notify();
    }

    // -- Actions --------------------------------------------------------------

    fn set_notice(&mut self, level: &'static str, text: impl Into<String>) {
        self.notice = Some((level, text.into()));
    }

    fn submit(&mut self, input_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let mut textareas = Vec::new();
        collect(
            &self.definition.layout,
            &mut textareas,
            &mut Vec::new(),
            &mut Vec::new(),
        );
        let Some((_, props)) = textareas.iter().find(|(id, _)| id == input_id) else {
            return;
        };
        let disabled = props
            .disabled
            .as_ref()
            .is_some_and(|d| path::condition(d, Scope::new(&self.data)));
        if disabled {
            return;
        }
        if let Some(a) = props.submit.clone() {
            self.run_action(&a, Some(input_id), None, window, cx);
        }
    }

    /// Runs an action from the definition. `item` is the template item the
    /// action was triggered from, if any.
    pub fn run_action(
        &mut self,
        spec: &ActionSpec,
        default_input: Option<&str>,
        item: Option<&Value>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut data = (*self.data).clone();
        data["input"] = self.input_values(cx);
        let mut scope = Scope::new(&data);
        if let Some(item) = item {
            scope = scope.with_item(item);
        }
        let current = self.connection.as_ref().map(Connection::session_ref);
        let resolved = action::resolve(spec, scope, current.as_ref());
        // Any other action cancels a Stop waiting for confirmation.
        if !matches!(resolved, Ok(Action::StopSession(_))) && self.pending_stop.take().is_some() {
            self.notice = None;
        }
        match resolved {
            Err(e) => self.set_notice("error", e),
            Ok(Action::SendPrompt { input }) => {
                self.send_prompt(input.as_deref().or(default_input), window, cx)
            }
            Ok(Action::Abort) => {
                self.send(command::abort());
            }
            Ok(Action::SendRpc(rpc)) => {
                self.send(rpc);
            }
            Ok(Action::OpenSession(s)) => self.open_session(s, cx),
            Ok(Action::NewSession { host, cwd }) => {
                self.new_session_host = None;
                self.new_session(host, cwd, cx)
            }
            Ok(Action::BeginNewSession(host)) => self.begin_new_session(host, window, cx),
            Ok(Action::CancelNewSession) => self.new_session_host = None,
            Ok(Action::ToggleHost(host)) => {
                match self.collapsed_hosts.iter().position(|h| *h == host) {
                    Some(i) => {
                        self.collapsed_hosts.remove(i);
                    }
                    None => self.collapsed_hosts.push(host),
                }
                self.save_state();
            }
            Ok(Action::StopSession(s)) => self.stop_session(s, cx),
            Ok(Action::SetFilter { field, value }) => {
                self.change_filter(|f| f.set(&field, &value));
            }
            Ok(Action::ToggleFilter { field, value }) => {
                self.change_filter(|f| f.toggle(&field, value.as_deref()));
            }
            Ok(Action::ResetFilter) => {
                self.change_filter(|f| {
                    *f = Filter::default();
                    Ok(())
                });
                // Controls that show the filter take its values again.
                self.refresh_data();
                self.reapply_widget_values(window, cx);
            }
            Ok(Action::SetView(v)) => self.set_view(&v, cx),
        }
        self.finish(cx);
    }

    /// Changes the filter and saves it when it changed.
    fn change_filter(&mut self, f: impl FnOnce(&mut Filter) -> Result<(), String>) {
        let mut next = self.filter.clone();
        if let Err(e) = f(&mut next) {
            return self.set_notice("error", e);
        }
        if next == self.filter {
            return;
        }
        self.filter = next;
        self.save_state();
    }

    fn save_state(&mut self) {
        let Some(path) = &self.state_path else {
            return;
        };
        let state = DeckState {
            filter: self.filter.clone(),
            collapsed_hosts: self.collapsed_hosts.clone(),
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

    /// Sets textareas with a `value` and selects with a `default` to those
    /// (after the data they bind to changed, e.g. a filter reset).
    fn reapply_widget_values(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (mut textareas, mut selects) = (Vec::new(), Vec::new());
        collect(
            &self.definition.layout,
            &mut textareas,
            &mut selects,
            &mut Vec::new(),
        );
        let scope = Scope::new(&self.data);
        for (id, props) in textareas {
            if let (Some(v), Some(state)) = (&props.value, self.inputs.get(&id)) {
                let text = path::interpolate(v, scope);
                state.update(cx, |s, cx| s.set_value(text, window, cx));
            }
        }
        for (id, props) in selects {
            if let (Some(d), Some(state)) = (&props.default, self.selects.get(&id)) {
                let value = path::interpolate(d, scope);
                state.update(cx, |s, cx| s.set_selected_value(&value, window, cx));
            }
        }
    }

    /// Switches the open session's view. Log and Screen exist for processes
    /// only; the Screen view polls screenshots while shown.
    fn set_view(&mut self, view: &str, cx: &mut Context<Self>) {
        let Some(conn) = &self.connection else {
            return self.set_notice("error", "set_view: no session is open");
        };
        let is_process = conn.kind == SessionKind::Process;
        let view = match (view, is_process) {
            ("transcript", false) => View::Transcript,
            ("log", true) => View::Log,
            ("screen", true) => View::Screen,
            (v, _) => {
                let kind = conn.kind.as_str();
                return self.set_notice(
                    "error",
                    format!("set_view: no `{v}` view for {kind} sessions"),
                );
            }
        };
        self.view = view;
        let poll = view == View::Screen;
        let Some(driver) = self.driver.as_mut() else {
            return;
        };
        if !poll {
            driver.screen = None;
            return;
        }
        if driver.screen.is_some() {
            return;
        }
        let Some(transport) = self.transport.clone() else {
            return;
        };
        let session = driver.session.clone();
        driver.screen = Some(cx.spawn(async move |this, cx| {
            loop {
                let (t, s) = (transport.clone(), session.clone());
                let r = cx
                    .background_spawn(async move { t.screenshot(&s).await })
                    .await;
                let failed = r.is_err();
                let alive = this.update(cx, |v, cx| {
                    match r {
                        Ok(screen) => {
                            v.screen = Some(screen);
                            v.screen_error = None;
                        }
                        Err(e) => v.screen_error = Some(format!("screenshot failed: {e:#}")),
                    }
                    v.finish(cx);
                });
                if alive.is_err() {
                    return;
                }
                let delay = if failed {
                    SCREEN_INTERVAL * 3
                } else {
                    SCREEN_INTERVAL
                };
                cx.background_executor().timer(delay).await;
            }
        }));
    }

    fn send_prompt(&mut self, input: Option<&str>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = input else {
            self.transcript
                .push_notice(NoticeLevel::Warning, "send_prompt: no input textarea");
            return;
        };
        let Some(state) = self.inputs.get(id).cloned() else {
            self.transcript.push_notice(
                NoticeLevel::Warning,
                format!("send_prompt: no textarea `{id}`"),
            );
            return;
        };
        let text = state.read(cx).value().to_string();
        if text.trim().is_empty() {
            return;
        }
        // The text stays in the input until it can be sent.
        if let Some(c) = &self.connection
            && !c.is_live()
        {
            let status = c.to_value(false, self.view, false)["status_text"]
                .as_str()
                .unwrap_or("")
                .to_owned();
            self.transcript.push_notice(
                NoticeLevel::Warning,
                format!("not connected ({status}): prompt not sent"),
            );
            return;
        }
        let behavior = self
            .transcript
            .streaming
            .then_some(StreamingBehavior::Steer);
        if self.send(command::prompt(&text, behavior)) {
            state.update(cx, |s, cx| s.set_value("", window, cx));
        }
    }

    /// Opens the new-session sheet for `host` and focuses its first field.
    fn begin_new_session(&mut self, host: String, window: &mut Window, cx: &mut Context<Self>) {
        self.new_session_host = Some(host);
        self.refresh_data();
        // The sheet's textarea: the first textarea inside a `sheet` node.
        if let Some(state) =
            sheet_textarea(&self.definition.layout).and_then(|id| self.inputs.get(&id).cloned())
        {
            state.update(cx, |s, cx| {
                s.set_value("", window, cx);
                s.focus(window, cx);
            });
        }
    }

    fn on_new_session_sheet(
        &mut self,
        _: &NewSessionSheet,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let host = self
            .connection
            .as_ref()
            .map(|c| c.host.clone())
            .unwrap_or_else(|| "local".to_owned());
        self.begin_new_session(host, window, cx);
        self.finish(cx);
    }

    fn on_dismiss(&mut self, _: &Dismiss, window: &mut Window, cx: &mut Context<Self>) {
        if self.new_session_host.take().is_some() {
            window.focus(&self.focus_handle, cx);
            self.finish(cx);
        } else {
            cx.propagate();
        }
    }

    fn on_abort_run(&mut self, _: &AbortRun, _: &mut Window, cx: &mut Context<Self>) {
        if self.transcript.streaming {
            self.send(command::abort());
            self.finish(cx);
        }
    }

    fn on_focus_filter(&mut self, _: &FocusFilter, window: &mut Window, cx: &mut Context<Self>) {
        let mut textareas = Vec::new();
        collect(
            &self.definition.layout,
            &mut textareas,
            &mut Vec::new(),
            &mut Vec::new(),
        );
        let search = textareas
            .iter()
            .find(|(_, p)| p.variant == Some(TextareaVariant::Search))
            .and_then(|(id, _)| self.inputs.get(id).cloned());
        if let Some(state) = search {
            state.update(cx, |s, cx| s.focus(window, cx));
        }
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

    /// Starts `pi --mode rpc` on `host`, then opens it.
    fn new_session(&mut self, host: String, cwd: Option<String>, cx: &mut Context<Self>) {
        let Some(transport) = self.transport.clone() else {
            return self.set_notice("error", "cannot start sessions here (no transport)");
        };
        if let Some(busy) = &self.busy {
            return self.set_notice("error", format!("busy: {busy}"));
        }
        let spec = sessions::new_session_spec(&host, cwd.as_deref());
        self.busy = Some(format!("starting pi on {host}…"));
        self.notice = None;
        cx.spawn(async move |this, cx| {
            let r = cx
                .background_spawn(async move { transport.run(&spec).await })
                .await;
            let _ = this.update(cx, |v, cx| {
                v.busy = None;
                match r {
                    Ok(s) => {
                        v.set_notice("info", format!("started {} on {}", s.id, s.host));
                        // Started in namespace pi-rpc: a deck session.
                        v.open_session_as(s, SessionKind::Deck, cx);
                        v.request_refresh();
                    }
                    Err(e) => v.set_notice("error", format!("starting pi on {host} failed: {e:#}")),
                }
                v.finish(cx);
            });
        })
        .detach();
    }

    /// Kills `session` (`babysit kill`). Only ever runs from an explicit
    /// action. A session that is not a deck session needs a second,
    /// confirming Stop (no other action in between).
    fn stop_session(&mut self, session: SessionRef, cx: &mut Context<Self>) {
        let Some(transport) = self.transport.clone() else {
            return self.set_notice("error", "cannot stop sessions here (no transport)");
        };
        if let Some(busy) = &self.busy {
            return self.set_notice("error", format!("busy: {busy}"));
        }
        let kind = self.kind_of(&session);
        if kind.is_read_only() && self.pending_stop.as_ref() != Some(&session) {
            self.set_notice(
                "error",
                format!(
                    "{} on {} is a {} session nursery did not start: click Stop again to kill it",
                    session.id,
                    session.host,
                    kind.as_str()
                ),
            );
            self.pending_stop = Some(session);
            return;
        }
        self.pending_stop = None;
        self.busy = Some(format!("stopping {} on {}…", session.id, session.host));
        self.notice = None;
        cx.spawn(async move |this, cx| {
            let target = session.clone();
            let r = cx
                .background_spawn(async move { transport.kill(&target).await })
                .await;
            let _ = this.update(cx, |v, cx| {
                v.busy = None;
                match r {
                    Ok(()) => v.set_notice(
                        "info",
                        format!("stopped {} on {}", session.id, session.host),
                    ),
                    Err(e) => v.set_notice(
                        "error",
                        format!("stopping {} on {} failed: {e:#}", session.id, session.host),
                    ),
                }
                v.request_refresh();
                v.finish(cx);
            });
        })
        .detach();
    }

    fn finish(&mut self, cx: &mut Context<Self>) {
        self.refresh_data();
        cx.notify();
    }

    // -- Widgets and data model ---------------------------------------------

    /// Creates textarea, select and list states for nodes that need them.
    fn sync_widgets(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut textareas = Vec::new();
        let mut selects = Vec::new();
        let mut lists = Vec::new();
        collect(
            &self.definition.layout,
            &mut textareas,
            &mut selects,
            &mut lists,
        );
        let mut inputs = (*self.inputs).clone();
        for (id, props) in textareas {
            if inputs.contains_key(&id) {
                continue;
            }
            let max_rows = props.max_rows.unwrap_or(8).max(1) as usize;
            let placeholder = props.placeholder.clone().unwrap_or_default();
            let initial = props
                .value
                .as_deref()
                .map(|v| path::interpolate(v, Scope::new(&self.data)));
            let state = cx.new(|cx| {
                let s = TextareaState::new(window, cx)
                    .auto_grow(1, max_rows)
                    .placeholder(placeholder)
                    .submit_on_enter(true);
                match initial {
                    Some(v) => s.default_value(v),
                    None => s,
                }
            });
            let input_id = id.clone();
            self._subscriptions.push(cx.subscribe_in(
                &state,
                window,
                move |view, _, event: &InputEvent, window, cx| match event {
                    InputEvent::PressEnter { .. } => view.submit(&input_id, window, cx),
                    InputEvent::Change => view.input_changed(&input_id, window, cx),
                    _ => {}
                },
            ));
            inputs.insert(id, state);
        }
        self.inputs = Rc::new(inputs);
        let mut select_states = (*self.selects).clone();
        for (id, _) in selects {
            if select_states.contains_key(&id) {
                continue;
            }
            let state = cx.new(|cx| OptionSelect::new(Vec::new(), None, window, cx));
            let select_id = id.clone();
            self._subscriptions.push(cx.subscribe_in(
                &state,
                window,
                move |view, _, event: &SelectEvent<Vec<String>>, window, cx| {
                    let SelectEvent::Confirm(_) = event;
                    view.select_changed(&select_id, window, cx);
                    cx.notify();
                },
            ));
            select_states.insert(id, state);
        }
        self.selects = Rc::new(select_states);
        for (id, follow_tail) in lists {
            self.lists.entry(id).or_insert_with(|| {
                let alignment = if follow_tail {
                    ListAlignment::Bottom
                } else {
                    ListAlignment::Top
                };
                let state = ListState::new(0, alignment, px(400.));
                if follow_tail {
                    state.set_follow_mode(FollowMode::Tail);
                }
                ListEntry {
                    state,
                    follow_tail,
                    items: Rc::new(Vec::new()),
                }
            });
        }
    }

    /// Keeps each select's options and default in line with the data model.
    fn sync_selects(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut nodes = Vec::new();
        collect(
            &self.definition.layout,
            &mut Vec::new(),
            &mut nodes,
            &mut Vec::new(),
        );
        for (id, props) in nodes {
            let Some(state) = self.selects.get(&id).cloned() else {
                continue;
            };
            let scope = Scope::new(&self.data);
            let options: Vec<String> = path::eval(&props.options, scope)
                .as_array()
                .map(|a| {
                    a.iter()
                        .map(|v| match v {
                            Value::String(s) => s.clone(),
                            other => other.to_string(),
                        })
                        .collect()
                })
                .unwrap_or_default();
            if self.select_options.get(&id) != Some(&options) {
                self.select_options.insert(id.clone(), options.clone());
                let items = options.clone();
                state.update(cx, |s, cx| s.set_items(items, window, cx));
            }
            let default = props
                .default
                .as_deref()
                .map(|d| path::interpolate(d, scope));
            if let Some(default) = default
                && state.read(cx).selected_value().is_none()
                && options.contains(&default)
            {
                state.update(cx, |s, cx| s.set_selected_value(&default, window, cx));
            }
        }
    }

    /// Runs a textarea's `change` action after the user edited it.
    pub fn input_changed(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let mut textareas = Vec::new();
        collect(
            &self.definition.layout,
            &mut textareas,
            &mut Vec::new(),
            &mut Vec::new(),
        );
        if let Some(a) = textareas
            .into_iter()
            .find(|(i, _)| i == id)
            .and_then(|(_, p)| p.change)
        {
            self.run_action(&a, Some(id), None, window, cx);
        }
    }

    /// Runs a select's `change` action after the user picked a value.
    pub fn select_changed(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let mut selects = Vec::new();
        collect(
            &self.definition.layout,
            &mut Vec::new(),
            &mut selects,
            &mut Vec::new(),
        );
        if let Some(a) = selects
            .into_iter()
            .find(|(i, _)| i == id)
            .and_then(|(_, p)| p.change)
        {
            self.run_action(&a, None, None, window, cx);
        }
    }

    fn input_values(&self, cx: &App) -> Value {
        let mut out: serde_json::Map<String, Value> = self
            .inputs
            .iter()
            .map(|(k, v)| (k.clone(), json!(v.read(cx).value().to_string())))
            .collect();
        for (k, v) in self.selects.iter() {
            let value = v.read(cx).selected_value().cloned().unwrap_or_default();
            out.insert(k.clone(), json!(value));
        }
        Value::Object(out)
    }

    /// Rebuilds the data model and updates list states.
    fn refresh_data(&mut self) {
        let ui_status = if self.ui_errors.is_empty() {
            "ok"
        } else {
            "error"
        };
        let current = self.connection.as_ref().map(Connection::session_ref);
        let stop_pending = current.is_some() && self.pending_stop == current;
        let session = match &self.connection {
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
        let mut transcript = self.transcript.to_value();
        // A read-only transcript that does not start at the beginning of the
        // output: a first row for the earlier part (loaded on scrolling up).
        if self.history_from.is_some()
            && let Some(items) = transcript["items"].as_array_mut()
        {
            items.insert(
                0,
                json!({"key": "earlier", "kind": "earlier", "loading": self.loading_earlier.is_some()}),
            );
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
        let data = json!({
            "session": session,
            "current": transcript,
            // Filled at render time from the input states.
            "input": {},
            "sessions": sessions::sidebar_items(
                &shown,
                &self.sidebar_hosts(),
                &self.collapsed_hosts,
                current.as_ref(),
            ),
            "filter": filter,
            "log": self.log.to_value(),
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
                "new_session": self.new_session_host.as_ref().map(|h| json!({
                    "host": h,
                    "label": sessions::host_label(h),
                })),
            },
            "ui": { "status": ui_status, "errors": self.ui_errors },
        });
        let mut list_nodes = Vec::new();
        collect_lists(&self.definition.layout, &mut list_nodes);
        // While a read-only backlog is replayed, the transcript and log lists
        // stay empty: filling them at every progress redraw showed the
        // history scrolling by from the start. They are filled once the
        // replay reaches the end.
        let loading = self
            .connection
            .as_ref()
            .is_some_and(|c| c.catch_up.is_some());
        for (id, items_path) in list_nodes {
            let Some(entry) = self.lists.get_mut(&id) else {
                continue;
            };
            if loading && !items_path.trim().starts_with("$.sessions") {
                if !entry.items.is_empty() {
                    entry.state.reset(0);
                    entry.items = Rc::new(Vec::new());
                }
                continue;
            }
            let new_items: Vec<Value> = path::eval(&items_path, Scope::new(&data))
                .as_array()
                .cloned()
                .unwrap_or_default();
            let old = &entry.items;
            let common = old.len().min(new_items.len());
            let same_prefix = old
                .iter()
                .zip(&new_items)
                .take(common)
                .all(|(a, b)| a.get("key") == b.get("key"));
            // Filling an empty list is a reset too: splicing into an empty
            // list left long top-aligned lists scrolled into the middle.
            if !same_prefix || new_items.len() < old.len() || old.is_empty() {
                entry.state.reset(new_items.len());
                if !entry.follow_tail {
                    // Anchored at the first item: without an anchor a long
                    // list filled at startup opened scrolled to the end.
                    entry.state.scroll_to(ListOffset {
                        item_ix: 0,
                        offset_in_item: px(0.),
                    });
                }
            } else {
                let changed: Vec<usize> = (0..common).filter(|&i| old[i] != new_items[i]).collect();
                if new_items.len() > old.len() {
                    entry
                        .state
                        .splice(old.len()..old.len(), new_items.len() - old.len());
                }
                if let (Some(&first), Some(&last)) = (changed.first(), changed.last()) {
                    entry.state.remeasure_items(first..last + 1);
                }
            }
            entry.items = Rc::new(new_items);
        }
        self.data = Rc::new(data);
    }

    fn env(&self, cx: &App) -> Env {
        Env {
            data: self.data.clone(),
            input: Rc::new(self.input_values(cx)),
            item: None,
            prefix: SharedString::default(),
            view: None,
            inputs: self.inputs.clone(),
            selects: self.selects.clone(),
            templates: Rc::new(self.definition.templates.clone()),
            lists: Rc::new(
                self.lists
                    .iter()
                    .map(|(k, v)| (k.clone(), (v.state.clone(), v.items.clone())))
                    .collect(),
            ),
            expanded: self.expanded.clone(),
            list_item: None,
            on_accent: false,
            dimmed: false,
            window_active: true,
        }
    }
}

impl Drop for DeckView {
    fn drop(&mut self) {
        self.close_session();
    }
}

/// Textareas, selects and virtual lists of a layout, in layout order.
fn collect(
    node: &Node,
    textareas: &mut Vec<(String, TextareaProps)>,
    selects: &mut Vec<(String, SelectProps)>,
    lists: &mut Vec<(String, bool)>,
) {
    match &node.kind {
        NodeKind::Textarea(p) => textareas.push((node.id.clone(), p.clone())),
        NodeKind::Select(p) => selects.push((node.id.clone(), p.clone())),
        NodeKind::VirtualList(p) => lists.push((node.id.clone(), p.follow_tail)),
        _ => {}
    }
    for c in &node.children {
        collect(c, textareas, selects, lists);
    }
}

/// Id of the first textarea inside a `sheet` node.
fn sheet_textarea(node: &Node) -> Option<String> {
    fn first_textarea(n: &Node) -> Option<String> {
        if let NodeKind::Textarea(_) = n.kind {
            return Some(n.id.clone());
        }
        n.children.iter().find_map(first_textarea)
    }
    if let NodeKind::Sheet(_) = node.kind {
        return first_textarea(node);
    }
    node.children.iter().find_map(sheet_textarea)
}

fn collect_lists(node: &Node, out: &mut Vec<(String, String)>) {
    if let NodeKind::VirtualList(p) = &node.kind {
        out.push((node.id.clone(), p.items.clone()));
    }
    for c in &node.children {
        collect_lists(c, out);
    }
}

impl Render for DeckView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_selects(window, cx);
        if self.focus_pending {
            self.focus_pending = false;
            let mut textareas = Vec::new();
            collect(
                &self.definition.layout,
                &mut textareas,
                &mut Vec::new(),
                &mut Vec::new(),
            );
            let target = textareas
                .iter()
                .find(|(_, p)| p.autofocus)
                .and_then(|(id, _)| self.inputs.get(id).cloned());
            match target {
                Some(state) => state.update(cx, |s, cx| s.focus(window, cx)),
                // Something must hold focus for key bindings (⌘N, Esc) to
                // reach the deck.
                None => window.focus(&self.focus_handle, cx),
            }
        }
        let title = match &self.connection {
            Some(c) => format!("nursery — {} on {}", c.id, c.host),
            None => "nursery".to_owned(),
        };
        if title != self.title {
            window.set_window_title(&title);
            self.title = title;
        }
        let mut env = self.env(cx);
        env.view = Some(cx.entity().downgrade());
        env.window_active = window.is_window_active();
        let p = Palette::global(cx);
        div()
            .size_full()
            .flex()
            .flex_col()
            .track_focus(&self.focus_handle)
            .key_context("Deck")
            .on_action(cx.listener(Self::on_new_session_sheet))
            .on_action(cx.listener(Self::on_dismiss))
            .on_action(cx.listener(Self::on_abort_run))
            .on_action(cx.listener(Self::on_focus_filter))
            .font_family(UI_FONT)
            .text_size(px(13.))
            .text_color(p.label)
            .child(render_node(&self.definition.layout, &env, cx))
    }
}

#[cfg(test)]
mod tests;
