//! The deck window: session list, the open session, actions and the data
//! model the definition binds to.
//!
//! One session driver at a time: opening a session drops the previous
//! driver (its command channel and task), which ends `run_session` and kills
//! its attach process. The session itself keeps running.

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use futures::StreamExt as _;
use futures::channel::mpsc::{self, UnboundedSender};
use futures::future::{Either, select};
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::input::{InputEvent, TextareaState};
use gpui_kit::component::select::{SelectEvent, SelectState};
use gpui_kit::*;
use pi_deck_core::protocol::{StreamingBehavior, command};
use pi_deck_core::reducer::{NoticeLevel, Transcript};
use pi_deck_core::sessions::{self, NAMESPACE, POLL_INTERVAL};
use pi_deck_core::sync::{ConnState, Update, exit_text, run_session};
use pi_deck_core::transport::{
    SessionInfo, SessionRef, SessionState, SharedTransport, Transport as _,
};
use pi_deck_core::ui::action::{self, Action};
use pi_deck_core::ui::path::{self, Scope};
use pi_deck_core::ui::{ActionSpec, Definition, Issue, Node, NodeKind, SelectProps, TextareaProps};
use serde_json::{Value, json};

use crate::interpret::{Env, render_node};

/// State of a `select` node: its options are strings.
pub type OptionSelect = SelectState<Vec<String>>;

/// The open session's connection, shown through `$.session`.
#[derive(Debug, Clone)]
pub struct Connection {
    pub host: String,
    pub id: String,
    pub state: ConnState,
    pub offset: u64,
}

impl Connection {
    pub fn new(session: &SessionRef) -> Self {
        Self {
            host: session.host.clone(),
            id: session.id.clone(),
            state: ConnState::Connecting,
            offset: 0,
        }
    }
    fn session_ref(&self) -> SessionRef {
        SessionRef::new(self.host.clone(), self.id.clone())
    }
    /// Synced and attached: commands go out now.
    pub fn is_live(&self) -> bool {
        self.state == ConnState::Live
    }
    /// `$.session` for bindings.
    fn to_value(&self, streaming: bool) -> Value {
        let (status, text) = match &self.state {
            ConnState::Connecting => ("connecting", "connecting…".to_owned()),
            ConnState::Live => ("live", "live".to_owned()),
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
        json!({
            "open": true,
            "running": status != "exited",
            "connected": live,
            "connecting": status == "connecting",
            "reconnecting": status == "reconnecting",
            "exited": status == "exited",
            "can_abort": live && streaming,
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

/// The running driver of the open session.
struct Driver {
    session: SessionRef,
    commands: UnboundedSender<Value>,
    /// Set when `run_session` has returned (session exited, or an error).
    done: Arc<AtomicBool>,
    /// `run_session` on the background executor.
    run: Task<()>,
    /// Applies the driver's updates to the view.
    pump: Task<()>,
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
    title: String,
    pollers: Vec<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

struct ListEntry {
    state: ListState,
    items: Rc<Vec<Value>>,
}

impl DeckView {
    /// A deck window. With a transport it polls the session list.
    pub fn new(
        definition: Definition,
        transport: Option<SharedTransport>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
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
            title: String::new(),
            pollers: Vec::new(),
            _subscriptions: Vec::new(),
        };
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
        let list = cx.spawn(async move |this, cx| {
            loop {
                let t = transport.clone();
                let r = cx
                    .background_spawn(async move { t.list(NAMESPACE).await })
                    .await;
                if this.update(cx, |v, cx| v.set_sessions(r, cx)).is_err() {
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
            Ok(rows) => {
                self.sessions = rows;
                self.list_error = None;
            }
            // The last list is kept.
            Err(e) => self.list_error = Some(format!("session list failed: {e:#}")),
        }
        self.list_loaded = true;
        self.finish(cx);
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

    /// Opens `session`, replacing the open one. Opening the open session
    /// again only reconnects when its driver has stopped.
    pub fn open_session(&mut self, session: SessionRef, cx: &mut Context<Self>) {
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
        self.expanded = Rc::new(HashMap::new());
        self.connection = Some(Connection::new(&session));
        let (cmd_tx, cmd_rx) = mpsc::unbounded();
        let (up_tx, mut up_rx) = mpsc::unbounded();
        let target = session.clone();
        let done = Arc::new(AtomicBool::new(false));
        let done_flag = done.clone();
        // The driver is runtime-agnostic (async-process / async-io): it runs
        // on GPUI's background executor, no tokio.
        let run = cx.background_spawn(async move {
            if let Err(e) = run_session(&transport, target, cmd_rx, up_tx).await {
                eprintln!("pi-deck: session driver: {e:#}");
            }
            done_flag.store(true, Ordering::SeqCst);
        });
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
            commands: cmd_tx,
            done,
            run,
            pump,
        });
        self.focus_pending = true;
        self.finish(cx);
    }

    /// Ends the open session's driver. The session keeps running.
    fn close_session(&mut self) {
        if let Some(Driver {
            commands,
            run,
            pump,
            ..
        }) = self.driver.take()
        {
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
                Update::Reset { .. } => conn.state = ConnState::Live,
                Update::State(s) => conn.state = s.clone(),
                Update::Offset(o) => conn.offset = *o,
                _ => {}
            }
            u.apply_to(&mut self.transcript);
        }
        if updates
            .iter()
            .any(|u| matches!(u, Update::State(ConnState::Exited(_))))
        {
            self.request_refresh();
        }
        self.finish(cx);
    }

    /// Sends a pi command through the open session's driver. While it
    /// reconnects, commands wait and go out once attached again. An
    /// `extension_ui_response` marks its dialog as answered.
    fn send(&mut self, cmd: Value) -> bool {
        let sent = match &self.driver {
            Some(d) => d.commands.unbounded_send(cmd.clone()).is_ok(),
            None => false,
        };
        if !sent {
            let ty = cmd.get("type").and_then(Value::as_str).unwrap_or("command");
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
        match action::resolve(spec, scope, current.as_ref()) {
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
            Ok(Action::NewSession { host, cwd }) => self.new_session(host, cwd, cx),
            Ok(Action::StopSession(s)) => self.stop_session(s, cx),
        }
        self.finish(cx);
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
            let status = c.to_value(false)["status_text"]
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
                        v.open_session(s, cx);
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
    /// action.
    fn stop_session(&mut self, session: SessionRef, cx: &mut Context<Self>) {
        let Some(transport) = self.transport.clone() else {
            return self.set_notice("error", "cannot stop sessions here (no transport)");
        };
        if let Some(busy) = &self.busy {
            return self.set_notice("error", format!("busy: {busy}"));
        }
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
            let state = cx.new(|cx| {
                TextareaState::new(window, cx)
                    .auto_grow(1, max_rows)
                    .placeholder(placeholder)
                    .submit_on_enter(true)
            });
            let input_id = id.clone();
            self._subscriptions.push(cx.subscribe_in(
                &state,
                window,
                move |view, _, event: &InputEvent, window, cx| {
                    if let InputEvent::PressEnter { .. } = event {
                        view.submit(&input_id, window, cx);
                    }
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
            self._subscriptions
                .push(cx.subscribe(&state, |_, _, _: &SelectEvent<Vec<String>>, cx| cx.notify()));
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
        let session = match &self.connection {
            Some(c) => c.to_value(self.transcript.streaming),
            None => json!({
                "open": false, "running": false, "connected": false, "connecting": false,
                "reconnecting": false, "exited": false, "can_abort": false,
                "host": "", "id": "", "status": "none", "status_text": "", "offset": 0,
                "reconnect_offset": null, "exit_state": null, "exit_code": null, "error": null,
            }),
        };
        let data = json!({
            "session": session,
            "current": self.transcript.to_value(),
            // Filled at render time from the input states.
            "input": {},
            "sessions": sessions::session_rows(&self.sessions, current.as_ref()),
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
            },
            "ui": { "status": ui_status, "errors": self.ui_errors },
        });
        let mut list_nodes = Vec::new();
        collect_lists(&self.definition.layout, &mut list_nodes);
        for (id, items_path) in list_nodes {
            let Some(entry) = self.lists.get_mut(&id) else {
                continue;
            };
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
            if !same_prefix || new_items.len() < old.len() {
                entry.state.reset(new_items.len());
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
        let mut data = (*self.data).clone();
        data["input"] = self.input_values(cx);
        Env {
            data: Rc::new(data),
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
            if let Some(state) = target {
                state.update(cx, |s, cx| s.focus(window, cx));
            }
        }
        let title = match &self.connection {
            Some(c) => format!("pi-deck — {} on {}", c.id, c.host),
            None => "pi-deck".to_owned(),
        };
        if title != self.title {
            window.set_window_title(&title);
            self.title = title;
        }
        let mut env = self.env(cx);
        env.view = Some(cx.entity().downgrade());
        let theme = cx.theme();
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(render_node(&self.definition.layout, &env, cx))
    }
}

#[cfg(test)]
mod tests;
