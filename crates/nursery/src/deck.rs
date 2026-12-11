//! The deck window: a client of the engine. It holds view state only (the
//! definition, input and select states, list states, expanded blocks,
//! resized containers, focus, the new-session sheet, the appearance), keeps a local copy of the
//! engine's data model `$` from its events, and sends it resolved actions.

use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;

use futures::StreamExt as _;
use gpui_kit::component::input::{InputEvent, TextareaState};
use gpui_kit::component::select::{SelectEvent, SelectState};
use gpui_kit::*;
use nursery_core::engine::{Action, EngineHandle, Event, Op, patch};
use nursery_core::transport::SessionRef;
use nursery_core::ui::action::{self as ui_action, Action as UiAction};
use nursery_core::ui::path::{self, Scope};
use nursery_core::ui::{
    ActionSpec, Definition, Issue, Node, NodeKind, Resizable, SelectProps, TextareaProps,
    TextareaVariant,
};
use serde_json::{Value, json};

use crate::interpret::{Env, render_node};
use crate::style::{self, Accent, Palette, UI_FONT};
use crate::window_state;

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

/// What to do when the engine answers an action.
enum Then {
    Nothing,
    /// Clear the textarea (its prompt was sent).
    ClearInput(Entity<TextareaState>),
    /// Set controls to the values they bind to, once the data shows them.
    ReapplyWidgets,
    /// Earlier output was loaded (or not).
    LoadedEarlier,
}

pub struct DeckView {
    definition: Rc<Definition>,
    ui_errors: Vec<Issue>,
    /// `None` in `ui render`: data is set directly.
    engine: Option<EngineHandle>,
    window_handle: AnyWindowHandle,
    /// The engine's data model plus the view's keys (`ui`,
    /// `deck.new_session`, a local notice).
    data: Rc<Value>,
    /// The engine revision `data` shows.
    rev: u64,
    /// Reapply widget values once this revision is shown.
    reapply_at: Option<u64>,
    /// `$.deck.notice` as the engine sent it.
    engine_notice: Value,
    /// An action the view could not resolve: shown as the notice until the
    /// next action or engine notice.
    local_notice: Option<String>,
    /// A `load_earlier` was sent and not answered yet.
    loading_earlier: bool,
    /// The engine's event stream ended: shown as the notice from then on.
    engine_stopped: bool,
    /// Counts subscriptions to the engine's events (see `follow_events`).
    events_generation: u64,
    inputs: Rc<HashMap<String, Entity<TextareaState>>>,
    selects: Rc<HashMap<String, Entity<OptionSelect>>>,
    select_options: HashMap<String, Vec<String>>,
    lists: HashMap<String, ListEntry>,
    /// Collapsibles the user toggled (element id → open), for the open
    /// session.
    expanded: Rc<HashMap<SharedString, bool>>,
    focus_pending: bool,
    title: String,
    /// The host the new-session sheet starts a session on, while it is open.
    new_session_host: Option<String>,
    /// The session the rename sheet renames, while it is open.
    rename_target: Option<SessionRef>,
    /// The pressable or `hover_group` container under the pointer.
    hovered: Option<SharedString>,
    /// Widths the user gave `resizable` containers, by node id (clamped to
    /// each node's limits when rendered).
    widths: Rc<HashMap<String, f32>>,
    /// The edge drag in progress.
    resizing: Option<Resize>,
    /// `window.json`, where the bounds and `widths` are saved (`None` in
    /// `ui render` and tests).
    window_state: Option<PathBuf>,
    accent: Accent,
    focus_handle: FocusHandle,
    _events: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

/// A drag on the right edge of a `resizable` container.
struct Resize {
    /// Its node id.
    id: String,
    /// Where the pointer went down, in window coordinates.
    down_x: Pixels,
    /// Its width then.
    start: f32,
    /// The width changed: save it when the drag ends.
    changed: bool,
}

struct ListEntry {
    state: ListState,
    follow_tail: bool,
    /// The binding of its items (`$.current.items`).
    items_path: String,
    items: Rc<Vec<Value>>,
}

impl DeckView {
    /// A deck window on `engine`.
    pub fn new(
        definition: Definition,
        engine: Option<EngineHandle>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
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
            engine: engine.clone(),
            window_handle: window.window_handle(),
            data: Rc::new(json!({})),
            rev: 0,
            reapply_at: None,
            engine_notice: Value::Null,
            local_notice: None,
            loading_earlier: false,
            engine_stopped: false,
            events_generation: 0,
            inputs: Rc::new(HashMap::new()),
            selects: Rc::new(HashMap::new()),
            select_options: HashMap::new(),
            lists: HashMap::new(),
            expanded: Rc::new(HashMap::new()),
            focus_pending: true,
            title: String::new(),
            new_session_host: None,
            rename_target: None,
            hovered: None,
            widths: Rc::new(HashMap::new()),
            resizing: None,
            window_state: None,
            accent,
            focus_handle: cx.focus_handle(),
            _events: None,
            _subscriptions: vec![appearance, activation],
        };
        if let Some(engine) = engine {
            // Before subscribing: the snapshot has only the fields in use.
            engine.set_uses(view.definition.uses);
            let mut rx = engine.subscribe();
            // The snapshot comes at once. Data first: textareas take their
            // initial `value` from it.
            match futures::executor::block_on(rx.next()) {
                Some(Event::Snapshot { rev, data }) => view.set_engine_data(rev, data),
                _ => view.engine_stopped = true,
            }
            view.follow_events(rx, window, cx);
        }
        view.compose();
        view.sync_widgets(window, cx);
        view.sync_all_lists();
        view
    }

    #[cfg(test)]
    pub fn data(&self) -> &Value {
        &self.data
    }

    #[cfg(test)]
    pub fn list_item_count(&self, id: &str) -> usize {
        self.lists[id].state.item_count()
    }

    /// Applies the events of `rx` as they come. When the stream ends (the
    /// engine stopped), says so.
    fn follow_events(
        &mut self,
        mut rx: futures::channel::mpsc::UnboundedReceiver<Event>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A later subscription replaces this one: its task stops applying
        // events even before it is dropped.
        self.events_generation += 1;
        let generation = self.events_generation;
        self._events = Some(cx.spawn_in(window, async move |this, cx| {
            while let Some(e) = rx.next().await {
                // Apply everything available as one batch.
                let mut batch = vec![e];
                while let Ok(e) = rx.try_recv() {
                    batch.push(e);
                }
                let current = this.update_in(cx, |v, window, cx| {
                    let current = v.events_generation == generation;
                    if current {
                        v.apply_events(batch, window, cx);
                    }
                    current
                });
                if !matches!(current, Ok(true)) {
                    return;
                }
            }
            let _ = this.update(cx, |v, cx| {
                if v.events_generation == generation {
                    v.set_engine_stopped(cx);
                }
            });
        }));
    }

    /// Subscribes again: the engine sends a fresh snapshot (after a patch
    /// that did not apply, the local copy of `$` differs from the
    /// engine's).
    fn resubscribe(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(engine) = &self.engine else { return };
        let rx = engine.subscribe();
        // Replaces (and so ends) the task that follows the old stream.
        self.follow_events(rx, window, cx);
    }

    fn set_engine_stopped(&mut self, cx: &mut Context<Self>) {
        self.engine_stopped = true;
        self.compose();
        cx.notify();
    }

    /// Shows a data model without an engine (`ui render`).
    pub fn show_data(&mut self, data: Value, cx: &mut Context<Self>) {
        self.set_engine_data(0, data);
        self.compose();
        self.sync_all_lists();
        cx.notify();
    }

    /// Replaces the definition (hot reload). Widget state is kept by node id.
    pub fn set_definition(
        &mut self,
        definition: Definition,
        errors: Vec<Issue>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(engine) = &self.engine
            && definition.uses != self.definition.uses
        {
            engine.set_uses(definition.uses);
        }
        self.definition = Rc::new(definition);
        self.ui_errors = errors;
        self.compose();
        self.sync_widgets(window, cx);
        self.sync_all_lists();
        cx.notify();
    }

    /// Keeps the last good definition and shows the errors.
    pub fn set_ui_errors(&mut self, errors: Vec<Issue>, cx: &mut Context<Self>) {
        self.ui_errors = errors;
        self.compose();
        cx.notify();
    }

    /// Opens `session` (with the kind of its list row, once the list is
    /// loaded).
    pub fn open_session(&mut self, session: SessionRef, cx: &mut Context<Self>) {
        self.send_action(
            Action::OpenSession {
                host: session.host,
                id: session.id,
            },
            Then::Nothing,
            cx,
        );
    }

    /// Reopens the session opened last, if it is still listed.
    pub fn restore_session(&mut self, cx: &mut Context<Self>) {
        self.send_action(Action::RestoreSession, Then::Nothing, cx);
    }

    // -- Engine data ----------------------------------------------------------

    fn set_engine_data(&mut self, rev: u64, data: Value) {
        self.rev = rev;
        self.engine_notice = data["deck"]["notice"].clone();
        self.data = Rc::new(data);
    }

    /// The open session (`$.session`).
    fn current_session(&self) -> Option<SessionRef> {
        let s = &self.data["session"];
        (s["open"] == true).then(|| {
            SessionRef::new(
                s["host"].as_str().unwrap_or_default(),
                s["id"].as_str().unwrap_or_default(),
            )
        })
    }

    /// Applies engine events to the data and the list states.
    fn apply_events(&mut self, events: Vec<Event>, window: &mut Window, cx: &mut Context<Self>) {
        let session_before = self.current_session();
        let prepended_before = self.data["current"]["prepended"].as_i64();
        let mut full = false;
        let mut diverged = false;
        let mut ops: Vec<Op> = Vec::new();
        for e in events {
            match e {
                Event::Snapshot { rev, data } => {
                    self.set_engine_data(rev, data);
                    full = true;
                    ops.clear();
                }
                Event::Patch {
                    rev,
                    ops: patch_ops,
                } => {
                    let data = Rc::make_mut(&mut self.data);
                    for op in &patch_ops {
                        if let Err(e) = patch::apply(data, op) {
                            eprintln!("nursery: bad patch: {e}; subscribing again");
                            full = true;
                            diverged = true;
                        }
                    }
                    self.rev = rev;
                    ops.extend(patch_ops);
                }
            }
        }
        let deck_changed = full || ops.iter().any(|op| op_path(op).starts_with("/deck"));
        if deck_changed {
            let notice = self.data["deck"]["notice"].clone();
            if notice != self.engine_notice {
                self.local_notice = None;
            }
            self.engine_notice = notice;
        }
        // Another session: its own collapsibles and focus.
        let session = self.current_session();
        if session != session_before {
            self.expanded = Rc::new(HashMap::new());
            self.focus_pending = true;
        }
        // Earlier output prepended: keep showing what was shown.
        let added = match (prepended_before, self.data["current"]["prepended"].as_i64()) {
            (Some(a), Some(b)) if session == session_before => b - a,
            _ => 0,
        };
        self.compose();
        self.sync_lists(&ops, full, added);
        if diverged {
            self.resubscribe(window, cx);
        }
        if self.reapply_at.is_some_and(|r| self.rev >= r) {
            self.reapply_at = None;
            self.reapply_widget_values(window, cx);
        }
        cx.notify();
    }

    /// Puts the view's keys into the data: `ui`, `deck.new_session`,
    /// `deck.rename` and the notice.
    fn compose(&mut self) {
        let ui_status = if self.ui_errors.is_empty() {
            "ok"
        } else {
            "error"
        };
        let d = Rc::make_mut(&mut self.data);
        d["ui"] = json!({ "status": ui_status, "errors": self.ui_errors });
        d["deck"]["new_session"] = match &self.new_session_host {
            Some(h) => json!({"host": h, "label": nursery_core::sessions::host_label(h)}),
            None => Value::Null,
        };
        d["deck"]["rename"] = match &self.rename_target {
            Some(s) => {
                let title = session_title(d, s);
                json!({"host": s.host, "id": s.id,
                    "label": title.clone().unwrap_or_else(|| s.id.clone()), "title": title})
            }
            None => Value::Null,
        };
        d["deck"]["notice"] = match &self.local_notice {
            _ if self.engine_stopped => json!({"level": "error", "error": true,
                "text": "The engine stopped: nothing here updates any more. Restart nursery."}),
            Some(text) => json!({"level": "error", "error": true, "text": text}),
            None => self.engine_notice.clone(),
        };
    }

    /// Fills every list from the data.
    fn sync_all_lists(&mut self) {
        self.sync_lists(&[], true, 0);
    }

    /// Updates the list states after `ops` (all of them from the data when
    /// `full`). The transcript's items moved down by `added` (earlier output
    /// was loaded; negative when only its `earlier` row went).
    fn sync_lists(&mut self, ops: &[Op], full: bool, added: i64) {
        let data = self.data.clone();
        for entry in self.lists.values_mut() {
            let pointer = list_pointer(&entry.items_path);
            let resync = full
                || pointer.as_deref().is_none_or(|p| {
                    ops.iter().any(|op| {
                        let path = op_path(op);
                        let covers = path == p
                            || p.starts_with(path) && p[path.len()..].starts_with('/')
                            || path.starts_with(p) && path[p.len()..].starts_with('/');
                        covers && !matches!(op, Op::Splice { path, .. } if path == p)
                    })
                });
            let top = (added != 0 && pointer.as_deref() == Some("/current/items"))
                .then(|| entry.state.logical_scroll_top());
            if resync {
                let new = path::eval(&entry.items_path, Scope::new(&data))
                    .as_array()
                    .cloned()
                    .unwrap_or_default();
                update_list_state(entry, 0, new.len(), |i| &new[i]);
                entry.items = Rc::new(new);
            } else if let Some(p) = &pointer {
                for op in ops {
                    if let Op::Splice {
                        path,
                        start,
                        delete,
                        insert,
                    } = op
                        && path == p
                    {
                        splice_list(entry, *start, *delete, insert);
                    }
                }
            }
            // Keep showing what was shown: the old items moved by `added`.
            if let Some(top) = top {
                let moved = i64::try_from(top.item_ix).unwrap_or(i64::MAX) + added;
                entry.state.scroll_to(ListOffset {
                    item_ix: usize::try_from(moved.max(0)).unwrap_or(0),
                    offset_in_item: top.offset_in_item,
                });
            }
        }
    }

    /// Restores the widths of `resizable` containers and saves them (with
    /// the window bounds) to `path` from now on.
    pub fn keep_window_state(&mut self, path: PathBuf, widths: HashMap<String, f32>) {
        self.widths = Rc::new(widths);
        self.window_state = Some(path);
    }

    /// Saves the window bounds and container widths.
    pub fn save_window_state(&self, window: &Window) {
        if let Some(path) = &self.window_state {
            window_state::save(path, window.window_bounds(), &self.widths);
        }
    }

    /// The pointer went down at `x` on the right edge of the resizable
    /// container `id`, which is `width` wide.
    pub fn press_resize_edge(&mut self, id: String, x: Pixels, width: f32) {
        self.resizing = Some(Resize {
            id,
            down_x: x,
            start: width,
            changed: false,
        });
    }

    /// The pointer dragging the edge of `id` moved to `x`: its width
    /// follows, within `limits`.
    pub fn drag_resize_edge(
        &mut self,
        id: &str,
        x: Pixels,
        limits: Resizable,
        cx: &mut Context<Self>,
    ) {
        let Some(r) = self.resizing.as_mut().filter(|r| r.id == id) else {
            return;
        };
        let width = limits.clamp(r.start + f32::from(x - r.down_x));
        if self.widths.get(id) != Some(&width) {
            r.changed = true;
            Rc::make_mut(&mut self.widths).insert(id.to_owned(), width);
            cx.notify();
        }
    }

    /// The pointer went up: an edge drag ends and its width is saved.
    pub fn release_resize_edge(&mut self, window: &Window, cx: &mut Context<Self>) {
        let Some(r) = self.resizing.take() else {
            return;
        };
        if r.changed {
            self.save_window_state(window);
        }
        cx.notify();
    }

    /// Records that the pointer entered or left the container `id`, so its
    /// `hover_only` buttons show or hide on the next render.
    pub fn set_hovered(&mut self, id: SharedString, hovered: bool, cx: &mut Context<Self>) {
        let next = if hovered {
            Some(id)
        } else if self.hovered.as_ref() == Some(&id) {
            None
        } else {
            return;
        };
        if self.hovered != next {
            self.hovered = next;
            cx.notify();
        }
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

    /// Asks for the output before the transcript (its `earlier` row is
    /// shown).
    pub fn load_earlier(&mut self, cx: &mut Context<Self>) {
        if self.loading_earlier || self.engine.is_none() {
            return;
        }
        let Some(s) = self.current_session() else {
            return;
        };
        self.loading_earlier = true;
        self.send_action(
            Action::LoadEarlier {
                host: s.host,
                id: s.id,
            },
            Then::LoadedEarlier,
            cx,
        );
    }

    // -- Actions --------------------------------------------------------------

    fn set_local_notice(&mut self, text: impl Into<String>, cx: &mut Context<Self>) {
        self.local_notice = Some(text.into());
        self.compose();
        cx.notify();
    }

    /// Sends a resolved action; `then` runs with the answer.
    fn send_action(&mut self, action: Action, then: Then, cx: &mut Context<Self>) {
        let Some(engine) = &self.engine else {
            return self.set_local_notice("no engine: actions do nothing here", cx);
        };
        let reply = engine.action(action);
        let handle = self.window_handle;
        cx.spawn(async move |this, cx| {
            let result = reply.await;
            let _ = cx.update_window(handle, |_, window, cx| {
                this.update(cx, |v, cx| v.action_done(result, then, window, cx))
            });
        })
        .detach();
        if self.local_notice.take().is_some() {
            self.compose();
        }
        cx.notify();
    }

    /// Errors are shown by the engine (notices).
    fn action_done(
        &mut self,
        result: Result<Value, String>,
        then: Then,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match (then, result) {
            (Then::ClearInput(state), Ok(_)) => {
                state.update(cx, |s, cx| s.set_value("", window, cx));
            }
            (Then::ReapplyWidgets, Ok(r)) => {
                let rev = r["rev"].as_u64().unwrap_or(0);
                if self.rev >= rev {
                    self.reapply_widget_values(window, cx);
                } else {
                    self.reapply_at = Some(rev);
                }
            }
            (Then::LoadedEarlier, _) => self.loading_earlier = false,
            _ => {}
        }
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

    /// Runs an action from the definition: resolves its bindings (`$.input`,
    /// `item`) here and sends the result to the engine; the sheet is the
    /// view's own. `item` is the template item the action was triggered
    /// from, if any.
    pub fn run_action(
        &mut self,
        spec: &ActionSpec,
        default_input: Option<&str>,
        item: Option<&Value>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = self.input_values(cx);
        let mut scope = Scope::new(&self.data).with_input(&input);
        if let Some(item) = item {
            scope = scope.with_item(item);
        }
        let current = self.current_session();
        let resolved = ui_action::resolve(spec, scope, current.as_ref());
        let mut then = Then::Nothing;
        let action = match resolved {
            Err(e) => return self.set_local_notice(e, cx),
            Ok(UiAction::SendPrompt { input }) => {
                return self.send_prompt(input.as_deref().or(default_input), cx);
            }
            Ok(UiAction::BeginNewSession(host)) => {
                return self.begin_new_session(host, window, cx);
            }
            Ok(UiAction::CancelNewSession) => {
                self.new_session_host = None;
                self.compose();
                return cx.notify();
            }
            Ok(UiAction::BeginRename(session)) => {
                return self.begin_rename(session, window, cx);
            }
            Ok(UiAction::CancelRename) => {
                self.rename_target = None;
                self.compose();
                return cx.notify();
            }
            Ok(UiAction::RenameSession { session, title }) => {
                self.rename_target = None;
                self.compose();
                Action::RenameSession {
                    host: session.host,
                    id: session.id,
                    title: Some(title).filter(|t| !t.is_empty()),
                }
            }
            // Actions on the open session name the session this window
            // shows: the engine refuses them when it has opened another one
            // meanwhile.
            Ok(UiAction::Abort) => {
                let Some(s) = self.open_target("abort", cx) else {
                    return;
                };
                Action::Abort {
                    host: s.host,
                    id: s.id,
                }
            }
            Ok(UiAction::SendRpc(rpc)) => {
                let Some(s) = self.open_target("send_rpc", cx) else {
                    return;
                };
                Action::SendRpc {
                    host: s.host,
                    id: s.id,
                    rpc,
                }
            }
            Ok(UiAction::OpenSession(s)) => Action::OpenSession {
                host: s.host,
                id: s.id,
            },
            Ok(UiAction::NewSession { host, cwd }) => {
                self.new_session_host = None;
                self.compose();
                Action::NewSession { host, cwd }
            }
            Ok(UiAction::ToggleHost(host)) => Action::ToggleHost { host },
            Ok(UiAction::StopSession(s)) => Action::StopSession {
                host: s.host,
                id: s.id,
            },
            Ok(UiAction::SetFilter { field, value }) => Action::SetFilter { field, value },
            Ok(UiAction::ToggleFilter { field, value }) => Action::ToggleFilter { field, value },
            Ok(UiAction::ResetFilter) => {
                // Controls that show the filter take its values again.
                then = Then::ReapplyWidgets;
                Action::ResetFilter
            }
            Ok(UiAction::SetView(view)) => {
                let Some(s) = self.open_target("set_view", cx) else {
                    return;
                };
                Action::SetView {
                    host: s.host,
                    id: s.id,
                    view,
                }
            }
        };
        self.send_action(action, then, cx);
    }

    /// The open session, for an action on it (`name`); a notice when none
    /// is open.
    fn open_target(&mut self, name: &str, cx: &mut Context<Self>) -> Option<SessionRef> {
        let s = self.current_session();
        if s.is_none() {
            self.set_local_notice(format!("{name}: no session is open"), cx);
        }
        s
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

    /// Sends the text of textarea `input` to the open session; it is cleared
    /// once written to the session (it stays when it could not be).
    fn send_prompt(&mut self, input: Option<&str>, cx: &mut Context<Self>) {
        let Some(id) = input else {
            return self.set_local_notice("send_prompt: no input textarea", cx);
        };
        let Some(state) = self.inputs.get(id).cloned() else {
            return self.set_local_notice(format!("send_prompt: no textarea `{id}`"), cx);
        };
        let text = state.read(cx).value().to_string();
        if text.trim().is_empty() {
            return;
        }
        let Some(s) = self.open_target("send_prompt", cx) else {
            return;
        };
        self.send_action(
            Action::SendPrompt {
                host: s.host,
                id: s.id,
                text,
            },
            Then::ClearInput(state),
            cx,
        );
    }

    /// Opens the new-session sheet for `host` and focuses its first field.
    fn begin_new_session(&mut self, host: String, window: &mut Window, cx: &mut Context<Self>) {
        self.rename_target = None;
        self.new_session_host = Some(host);
        self.compose();
        self.focus_sheet_field(String::new(), window, cx);
        cx.notify();
    }

    /// Opens the rename sheet for `session`, its field holding the current
    /// title.
    fn begin_rename(&mut self, session: SessionRef, window: &mut Window, cx: &mut Context<Self>) {
        self.new_session_host = None;
        let title = session_title(&self.data, &session).unwrap_or_default();
        self.rename_target = Some(session);
        self.compose();
        self.focus_sheet_field(title, window, cx);
        cx.notify();
    }

    /// Sets and focuses the first textarea of the sheet shown now, with its
    /// text selected so typing replaces it (as renaming in Finder does).
    fn focus_sheet_field(&mut self, value: String, window: &mut Window, cx: &mut Context<Self>) {
        let scope = Scope::new(&self.data);
        if let Some(state) = sheet_textarea(&self.definition.layout, scope)
            .and_then(|id| self.inputs.get(&id).cloned())
        {
            state.update(cx, |s, cx| {
                s.set_value(value, window, cx);
                s.focus(window, cx);
                s.select_all(window, cx);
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
            .current_session()
            .map(|s| s.host)
            .unwrap_or_else(|| "local".to_owned());
        self.begin_new_session(host, window, cx);
    }

    fn on_dismiss(&mut self, _: &Dismiss, window: &mut Window, cx: &mut Context<Self>) {
        if self.new_session_host.take().is_some() | self.rename_target.take().is_some() {
            window.focus(&self.focus_handle, cx);
            self.compose();
            cx.notify();
        } else {
            cx.propagate();
        }
    }

    /// ⌘.: aborts the open session's run while it can be aborted.
    fn on_abort_run(&mut self, _: &AbortRun, _: &mut Window, cx: &mut Context<Self>) {
        if self.data["session"]["can_abort"] == true
            && let Some(s) = self.current_session()
        {
            self.send_action(
                Action::Abort {
                    host: s.host,
                    id: s.id,
                },
                Then::Nothing,
                cx,
            );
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

    // -- Widgets --------------------------------------------------------------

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
        for (id, follow_tail, items_path) in lists {
            let entry = self.lists.entry(id).or_insert_with(|| {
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
                    items_path: items_path.clone(),
                    items: Rc::new(Vec::new()),
                }
            });
            entry.items_path = items_path;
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
            hovered: self.hovered.clone(),
            in_hover: false,
            widths: self.widths.clone(),
        }
    }
}

fn op_path(op: &Op) -> &str {
    match op {
        Op::Set { path, .. } | Op::Remove { path } | Op::Splice { path, .. } => path,
    }
}

/// The JSON pointer of a plain `$.a.b` binding; `None` for anything else.
fn list_pointer(items_path: &str) -> Option<String> {
    let rest = items_path.trim().strip_prefix("$.")?;
    let ok = rest.split('.').all(|s| {
        !s.is_empty()
            && s.chars()
                .all(|c| c.is_alphanumeric() || c == '_' || c == '-')
    });
    ok.then(|| format!("/{}", rest.replace('.', "/")))
}

/// Updates a list state for new items (`new_len`, item `i` is `new_at(i)`);
/// the items before `from` are unchanged. Appending keeps the list where it
/// is; anything else that moves items resets it.
fn update_list_state<'a>(
    entry: &ListEntry,
    from: usize,
    new_len: usize,
    new_at: impl Fn(usize) -> &'a Value,
) {
    let old = &entry.items;
    let common = old.len().min(new_len);
    let same_prefix = (from..common).all(|i| old[i].get("key") == new_at(i).get("key"));
    // Filling an empty list is a reset too: splicing into an empty list left
    // long top-aligned lists scrolled into the middle.
    if !same_prefix || new_len < old.len() || old.is_empty() {
        entry.state.reset(new_len);
        if !entry.follow_tail {
            // Anchored at the first item: without an anchor a long list
            // filled at startup opened scrolled to the end.
            entry.state.scroll_to(ListOffset {
                item_ix: 0,
                offset_in_item: px(0.),
            });
        }
    } else {
        let changed: Vec<usize> = (from..common).filter(|&i| old[i] != *new_at(i)).collect();
        if new_len > old.len() {
            entry
                .state
                .splice(old.len()..old.len(), new_len - old.len());
        }
        if let (Some(&first), Some(&last)) = (changed.first(), changed.last()) {
            entry.state.remeasure_items(first..last + 1);
        }
    }
}

/// Applies an engine splice to a list.
fn splice_list(entry: &mut ListEntry, start: usize, delete: usize, insert: &[Value]) {
    let old_len = entry.items.len();
    if start + delete > old_len {
        eprintln!("nursery: splice out of range");
        return;
    }
    let new_len = old_len - delete + insert.len();
    {
        let old = entry.items.clone();
        let new_at = |i: usize| {
            if i < start {
                &old[i]
            } else if i < start + insert.len() {
                &insert[i - start]
            } else {
                &old[i - insert.len() + delete]
            }
        };
        update_list_state(entry, start, new_len, new_at);
    }
    Rc::make_mut(&mut entry.items).splice(start..start + delete, insert.iter().cloned());
}

/// Textareas, selects and virtual lists (id, follow tail, items) of a
/// layout, in layout order.
fn collect(
    node: &Node,
    textareas: &mut Vec<(String, TextareaProps)>,
    selects: &mut Vec<(String, SelectProps)>,
    lists: &mut Vec<(String, bool, String)>,
) {
    match &node.kind {
        NodeKind::Textarea(p) => textareas.push((node.id.clone(), p.clone())),
        NodeKind::Select(p) => selects.push((node.id.clone(), p.clone())),
        NodeKind::VirtualList(p) => lists.push((node.id.clone(), p.follow_tail, p.items.clone())),
        _ => {}
    }
    for c in &node.children {
        collect(c, textareas, selects, lists);
    }
}

/// Id of the first textarea inside a `sheet` node.
/// The first textarea of the first `sheet` node shown in `scope`.
fn sheet_textarea(node: &Node, scope: Scope<'_>) -> Option<String> {
    fn first_textarea(n: &Node) -> Option<String> {
        if let NodeKind::Textarea(_) = n.kind {
            return Some(n.id.clone());
        }
        n.children.iter().find_map(first_textarea)
    }
    if let NodeKind::Sheet(_) = node.kind {
        let shown = node
            .visible
            .as_ref()
            .is_none_or(|c| path::condition(c, scope));
        return shown.then(|| first_textarea(node)).flatten();
    }
    node.children.iter().find_map(|c| sheet_textarea(c, scope))
}

/// `session`'s title from its sidebar row in `data`.
fn session_title(data: &Value, session: &SessionRef) -> Option<String> {
    data["sessions"]
        .as_array()?
        .iter()
        .find(|r| r["kind"] == "session" && r["host"] == session.host && r["id"] == session.id)
        .and_then(|r| r["title"].as_str())
        .map(str::to_owned)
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
        let title = match self.current_session() {
            Some(s) => format!("nursery — {} on {}", s.id, s.host),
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
            // The resize cursor stays while an edge is dragged, wherever the
            // pointer is.
            .children(self.resizing.is_some().then(|| {
                canvas(
                    |_, _, _| (),
                    |_, _, window, _| window.set_window_cursor_style(CursorStyle::ResizeColumn),
                )
                .absolute()
            }))
    }
}

#[cfg(test)]
mod tests;
