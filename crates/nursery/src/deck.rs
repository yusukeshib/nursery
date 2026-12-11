//! The deck window: a client of the engine. It holds view state only (the
//! definition, input and select states, list states, expanded blocks,
//! resized containers, focus, the new-session sheet, the appearance), keeps a local copy of the
//! engine's data model `$` from its events, and sends it resolved actions.

use std::collections::HashMap;
use std::ops::Range;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use anyhow::Context as _;
use futures::StreamExt as _;
use gpui_kit::component::input::{
    Delete, Enter, InputEvent, MoveToNextWord, MoveToPreviousWord, Position, TextareaState,
};
use gpui_kit::component::select::{SelectEvent, SelectState};
use gpui_kit::component::{Icon, IconName, Sizable as _};
use gpui_kit::*;
use nursery_core::engine::{Action, EngineHandle, Event, Op, patch};
use nursery_core::transport::SessionRef;
use nursery_core::ui::action::{self as ui_action, LocalAction, Resolved};
use nursery_core::ui::path::{self, Scope};
use nursery_core::ui::{
    ActionProp, Definition, Issue, Node, NodeKind, Resizable, SelectProps, TextareaProps,
    TextareaVariant,
};
use serde_json::{Value, json};

use crate::interpret::{Env, render_node};
use crate::menu::{self, ContextMenuState};
use crate::style::{self, Accent, Palette, TextSize, UI_FONT};
use crate::{update, window_state};

/// A verified update the window offers.
struct UpdateOffer {
    /// The running bundle it replaces.
    bundle: PathBuf,
    staged: update::Staged,
    state: UpdateState,
    /// The user closed its toast (`dismiss_update`). Kept while the same
    /// build is offered again; a newer build or a restart shows the toast
    /// again. The sidebar notice stays either way.
    dismissed: bool,
}

#[derive(Debug, PartialEq)]
enum UpdateState {
    Ready,
    Installing,
    /// The install failed (the old bundle stays); retrying is allowed.
    Failed(String),
}

actions!(
    nursery,
    [
        /// Open the new-session sheet (⌘N) for the open session's host.
        NewSessionSheet,
        /// Close the sheet (Esc).
        Dismiss,
        /// Interrupt the run of the open session (⌘., and Esc in the
        /// composer): its queued messages go back to the composer.
        AbortRun,
        /// Put the open session's queued messages back in the composer
        /// (⌥↑, pi's `app.message.dequeue`).
        DequeueMessages,
        /// Focus the sidebar filter (⌘F).
        FocusFilter,
        /// One text size step up (⌘+).
        MakeTextBigger,
        /// One text size step down (⌘-).
        MakeTextSmaller,
        /// The default text size (⌘0).
        MakeTextNormalSize,
        /// Readline ⌃K: cut to the end of the line into the kill buffer.
        KillToEndOfLine,
        /// Readline ⌃U: cut to the start of the line into the kill buffer.
        KillToStartOfLine,
        /// Readline ⌃W: cut the word before the cursor into the kill buffer.
        KillWordBackward,
        /// Readline ⌃Y: insert the kill buffer.
        Yank,
        /// The open context menu: highlight the next / previous item.
        MenuDown,
        MenuUp,
        /// The open context menu: choose the highlighted item.
        MenuConfirm,
    ]
);

/// GPUI Kit's key context of text fields.
const INPUT_CONTEXT: &str = "Input";
/// GPUI Kit's key context of a (Markdown) text view.
const TEXT_VIEW_CONTEXT: &str = "TextView";

/// Key bindings of the deck window. Call after `gpui_kit::init`: the
/// readline keys here replace GPUI Kit's bindings of the same keys.
pub fn bind_keys(cx: &mut App) {
    let input = Some(INPUT_CONTEXT);
    cx.bind_keys([
        KeyBinding::new("cmd-n", NewSessionSheet, None),
        KeyBinding::new("escape", Dismiss, None),
        // While a context menu is open the deck holds focus (no text
        // field), so these reach it.
        KeyBinding::new("down", MenuDown, Some("ContextMenuOpen")),
        KeyBinding::new("up", MenuUp, Some("ContextMenuOpen")),
        KeyBinding::new("enter", MenuConfirm, Some("ContextMenuOpen")),
        KeyBinding::new("space", MenuConfirm, Some("ContextMenuOpen")),
        KeyBinding::new("cmd-.", AbortRun, None),
        KeyBinding::new("cmd-f", FocusFilter, None),
        KeyBinding::new("cmd-=", MakeTextBigger, None),
        KeyBinding::new("cmd-+", MakeTextBigger, None),
        KeyBinding::new("cmd-shift-=", MakeTextBigger, None),
        KeyBinding::new("cmd--", MakeTextSmaller, None),
        KeyBinding::new("cmd-0", MakeTextNormalSize, None),
        // Readline keys GPUI Kit's text fields lack on macOS (it binds
        // ⌃A/E/B/F/H; ⌃K deletes without keeping the text, so it is
        // replaced to feed ⌃Y).
        KeyBinding::new("ctrl-k", KillToEndOfLine, input),
        KeyBinding::new("ctrl-u", KillToStartOfLine, input),
        KeyBinding::new("ctrl-w", KillWordBackward, input),
        KeyBinding::new("ctrl-y", Yank, input),
        KeyBinding::new("ctrl-d", Delete, input),
        KeyBinding::new("alt-up", DequeueMessages, input),
        KeyBinding::new("alt-b", MoveToPreviousWord, input),
        KeyBinding::new("alt-f", MoveToNextWord, input),
        // ⌥Return inserts a line break, as ⇧Return does.
        KeyBinding::new(
            "alt-enter",
            Enter {
                secondary: false,
                shift: true,
            },
            input,
        ),
    ]);
}

/// State of a `select` node: its options are strings.
pub type OptionSelect = SelectState<Vec<String>>;

/// What to do when the engine answers an action.
enum Then {
    Nothing,
    /// Clear the textarea (its prompt was sent).
    ClearInput(Entity<TextareaState>),
    /// Put the texts taken from the queue (`abort`, `dequeue`) back in the
    /// composer; `dequeue` says when there were none.
    RestoreQueue {
        composer: Option<Entity<TextareaState>>,
        dequeue: bool,
    },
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
    /// A verified update of the app bundle, offered in `$.deck.update`.
    update: Option<UpdateOffer>,
    /// Told when the window becomes active, to check for updates after a
    /// long gap (release app bundles only).
    update_checker: Option<update::Checker>,
    /// The pressable under the pointer.
    hovered: Option<SharedString>,
    /// Widths the user gave `resizable` containers, by node id (clamped to
    /// each node's limits when rendered).
    widths: Rc<HashMap<String, f32>>,
    /// The edge drag in progress.
    resizing: Option<Resize>,
    /// The image shown in the preview sheet, while it is open.
    preview: Option<Preview>,
    /// A row's context menu, while it is open.
    context_menu: Option<ContextMenuState>,
    /// The text ⌃K, ⌃U and ⌃W cut last, for ⌃Y.
    kill_buffer: String,
    /// `window.json`, where the bounds and `widths` are saved (`None` in
    /// `ui render` and tests).
    window_state: Option<PathBuf>,
    accent: Accent,
    focus_handle: FocusHandle,
    _events: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

/// An image shown in the preview sheet: the image and its size in pixels.
pub struct Preview {
    image: Arc<Image>,
    size: Option<(f32, f32)>,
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
        let activation = cx.observe_window_activation(window, |v: &mut Self, window, cx| {
            if window.is_window_active()
                && let Some(checker) = &v.update_checker
            {
                checker.activated();
            }
            cx.notify();
        });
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
            update: None,
            update_checker: None,
            hovered: None,
            widths: Rc::new(HashMap::new()),
            resizing: None,
            preview: None,
            context_menu: None,
            kill_buffer: String::new(),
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

    /// Tells `checker` whenever the window becomes active.
    pub fn watch_updates(&mut self, checker: update::Checker) {
        self.update_checker = Some(checker);
    }

    /// Offers a verified update of `bundle` (`$.deck.update`), with its
    /// toast unless the user dismissed it for this build. Nothing is
    /// installed until the user runs `apply_update`.
    pub fn offer_update(
        &mut self,
        bundle: PathBuf,
        staged: update::Staged,
        cx: &mut Context<Self>,
    ) {
        if self
            .update
            .as_ref()
            .is_some_and(|u| u.state == UpdateState::Installing)
        {
            return;
        }
        let dismissed = self
            .update
            .as_ref()
            .is_some_and(|u| u.dismissed && u.staged.build == staged.build);
        self.update = Some(UpdateOffer {
            bundle,
            staged,
            state: UpdateState::Ready,
            dismissed,
        });
        self.compose();
        cx.notify();
    }

    /// Installs the offered update and restarts: replaces the bundle on a
    /// background thread, then opens the new one and quits. On failure the
    /// old bundle stays and the notice says why.
    fn apply_update(&mut self, cx: &mut Context<Self>) {
        let Some(offer) = &mut self.update else {
            return self.set_local_notice("apply_update: no update is ready", cx);
        };
        if offer.state == UpdateState::Installing {
            return;
        }
        offer.state = UpdateState::Installing;
        let (bundle, staged) = (offer.bundle.clone(), offer.staged.clone());
        self.compose();
        cx.notify();
        let task = cx.background_spawn(async move {
            update::install(&bundle, &staged)?;
            update::relaunch(&bundle).context("installed; quit and open nursery again")
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |v, cx| match result {
                Ok(()) => cx.quit(),
                Err(e) => {
                    eprintln!("nursery: update: {e:#}");
                    if let Some(u) = &mut v.update {
                        u.state = UpdateState::Failed(format!("{e:#}"));
                    }
                    v.compose();
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Hides the update toast for the offered build (`dismiss_update`).
    fn dismiss_update(&mut self, cx: &mut Context<Self>) {
        let Some(offer) = &mut self.update else {
            return self.set_local_notice("dismiss_update: no update is offered", cx);
        };
        offer.dismissed = true;
        self.compose();
        cx.notify();
    }

    /// Puts the view's keys into the data: `ui`, `deck.new_session`,
    /// `deck.rename`, `deck.update` and the notice.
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
        d["deck"]["update"] = match &self.update {
            Some(u) => {
                let (state, error) = match &u.state {
                    UpdateState::Ready => ("ready", None),
                    UpdateState::Installing => ("installing", None),
                    UpdateState::Failed(e) => ("failed", Some(e)),
                };
                json!({"version": u.staged.version, "state": state,
                    "ready": state == "ready", "installing": state == "installing",
                    "failed": state == "failed", "toast": !u.dismissed, "error": error})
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

    /// Saves the window bounds, container widths and text size.
    pub fn save_window_state(&self, window: &Window, cx: &App) {
        if let Some(path) = &self.window_state {
            let size = TextSize::global(cx);
            let size = (!size.is_default()).then_some(size.0);
            window_state::save(path, window.window_bounds(), &self.widths, size);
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
            self.save_window_state(window, cx);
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
            (Then::RestoreQueue { composer, dequeue }, Ok(r)) => {
                let texts = queued_texts(&r);
                if texts.is_empty() {
                    if dequeue {
                        self.set_local_notice("No queued messages to restore", cx);
                    }
                    return;
                }
                let Some(state) = composer else { return };
                state.update(cx, |s, cx| {
                    let text = restored_text(&texts, &s.value());
                    let end = text_end(&text);
                    s.set_value(text, window, cx);
                    s.set_cursor_position(end, window, cx);
                });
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
    /// `item`) here and sends the result to the engine, or carries out a
    /// window-only one (the sheets, reading the composer, updating). `item`
    /// is the template item the action was triggered from, if any.
    pub fn run_action(
        &mut self,
        prop: &ActionProp,
        default_input: Option<&str>,
        item: Option<&Value>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(spec) = prop.spec() else {
            let name = prop.name().unwrap_or_default();
            return self.set_local_notice(format!("unknown action `{name}`"), cx);
        };
        let input = self.input_values(cx);
        let mut scope = Scope::new(&self.data).with_input(&input);
        if let Some(item) = item {
            scope = scope.with_item(item);
        }
        let current = self.current_session();
        let resolved = ui_action::resolve(
            spec,
            ui_action::Context {
                scope,
                current: current.as_ref(),
                textarea: default_input,
            },
        );
        let action = match resolved {
            Err(e) => return self.set_local_notice(e, cx),
            Ok(Resolved::Local(local)) => return self.run_local(local, window, cx),
            Ok(Resolved::Engine(action)) => action,
        };
        let then = match &action {
            // Starting or renaming closes its sheet.
            Action::NewSession { .. } => {
                self.new_session_host = None;
                self.sheet_closed(window, cx);
                Then::Nothing
            }
            Action::RenameSession { .. } => {
                self.rename_target = None;
                self.sheet_closed(window, cx);
                Then::Nothing
            }
            // Controls that show the filter take its values again.
            Action::ResetFilter => Then::ReapplyWidgets,
            // The queued messages go back to the textarea that ran it, or
            // the composer.
            Action::Abort { .. } | Action::Dequeue { .. } => Then::RestoreQueue {
                composer: default_input
                    .and_then(|id| self.inputs.get(id).cloned())
                    .or_else(|| self.composer_state()),
                dequeue: matches!(action, Action::Dequeue { .. }),
            },
            _ => Then::Nothing,
        };
        self.send_action(action, then, cx);
    }

    /// Carries out a window-only action.
    fn run_local(&mut self, action: LocalAction, window: &mut Window, cx: &mut Context<Self>) {
        match action {
            LocalAction::SendPrompt { input } => self.send_prompt(&input, cx),
            LocalAction::BeginNewSession { host } => self.begin_new_session(host, window, cx),
            LocalAction::CancelNewSession => {
                self.new_session_host = None;
                self.sheet_closed(window, cx);
                cx.notify();
            }
            LocalAction::BeginRename(session) => self.begin_rename(session, window, cx),
            LocalAction::CancelRename => {
                self.rename_target = None;
                self.sheet_closed(window, cx);
                cx.notify();
            }
            LocalAction::ApplyUpdate => self.apply_update(cx),
            LocalAction::DismissUpdate => self.dismiss_update(cx),
        }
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
    fn send_prompt(&mut self, id: &str, cx: &mut Context<Self>) {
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

    /// A sheet closed: its field (hidden now) gives up focus, which goes
    /// back to the composer on the next render.
    fn sheet_closed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus_handle, cx);
        self.compose();
    }

    // -- Context menu ---------------------------------------------------------

    /// Opens a row's context menu at `at` (window coordinates); the window
    /// takes focus, so the arrow keys, Return and Esc go to the menu.
    pub fn open_context_menu(
        &mut self,
        at: Point<Pixels>,
        entries: Vec<nursery_core::ui::MenuEntry>,
        item: Option<Rc<Value>>,
        cx: &mut Context<Self>,
    ) {
        // The deck takes focus on the next render (see
        // `keep_composer_focus`), so the menu's keys reach it.
        self.context_menu = Some(ContextMenuState {
            at,
            entries,
            item,
            highlighted: None,
        });
        cx.notify();
    }

    pub fn close_context_menu(&mut self, cx: &mut Context<Self>) {
        if self.context_menu.take().is_some() {
            self.compose();
            cx.notify();
        }
    }

    /// The pointer entered (or left) row `i` of the menu.
    pub fn highlight_menu_row(&mut self, i: usize, hovered: bool, cx: &mut Context<Self>) {
        if let Some(m) = &mut self.context_menu {
            if hovered {
                m.highlighted = Some(i);
            } else if m.highlighted == Some(i) {
                m.highlighted = None;
            }
            cx.notify();
        }
    }

    /// Arrow keys, Return and Esc while the context menu is open. Returns
    /// whether the key was the menu's.
    fn menu_key(&mut self, key: &str, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(m) = &self.context_menu else {
            return false;
        };
        let mut env = self.env(cx);
        env.view = Some(cx.entity().downgrade());
        let rows = m.rows(&env);
        match key {
            "down" | "up" => {
                let next = menu::step(&rows, m.highlighted, key == "down");
                if let Some(m) = &mut self.context_menu {
                    m.highlighted = next;
                }
                cx.notify();
            }
            "enter" | "space" => {
                let chosen = m.highlighted.and_then(|i| match rows.get(i) {
                    Some(menu::Row::Item {
                        action: Some(a), ..
                    }) => Some(a.clone()),
                    _ => None,
                });
                let item = m.item.clone();
                self.close_context_menu(cx);
                if let Some(a) = chosen {
                    self.run_action(&a, None, item.as_deref(), window, cx);
                }
            }
            "escape" => self.close_context_menu(cx),
            // Other keys are eaten while the menu is open.
            _ => {}
        }
        true
    }

    fn on_dismiss(&mut self, _: &Dismiss, window: &mut Window, cx: &mut Context<Self>) {
        if self.context_menu.is_some() {
            self.close_context_menu(cx);
        } else if self.preview.is_some() {
            self.close_preview(window, cx);
        } else if self.new_session_host.take().is_some() | self.rename_target.take().is_some() {
            self.sheet_closed(window, cx);
            cx.notify();
        } else if let Some(dismiss) = sheet_dismiss(&self.definition.layout, Scope::new(&self.data))
        {
            // A sheet the data shows: its `dismiss` action closes it.
            self.run_action(&dismiss, None, None, window, cx);
        } else if self.can_abort() && self.composer_focused(window, cx) {
            // Nothing else to dismiss: Esc in the composer interrupts the
            // run, as in pi.
            self.interrupt(cx);
        } else {
            cx.propagate();
        }
    }

    /// ⌘.: interrupts the open session's run while it can be aborted.
    fn on_abort_run(&mut self, _: &AbortRun, _: &mut Window, cx: &mut Context<Self>) {
        if self.can_abort() {
            self.interrupt(cx);
        }
    }

    /// ⌥↑ in the composer: its queued messages go back to it.
    fn on_dequeue_messages(
        &mut self,
        _: &DequeueMessages,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let composer = self.composer(cx);
        let focused = composer
            .as_ref()
            .is_some_and(|c| c.read(cx).focus_handle(cx).is_focused(window));
        match self.current_session() {
            Some(s) if focused => self.send_action(
                Action::Dequeue {
                    host: s.host,
                    id: s.id,
                },
                Then::RestoreQueue {
                    composer,
                    dequeue: true,
                },
                cx,
            ),
            _ => cx.propagate(),
        }
    }

    /// The open session has a run to abort.
    fn can_abort(&self) -> bool {
        self.data["session"]["can_abort"] == true
    }

    /// The composer has focus (and can take it: see [`Self::composer`]).
    fn composer_focused(&self, window: &Window, cx: &App) -> bool {
        self.composer(cx)
            .is_some_and(|c| c.read(cx).focus_handle(cx).is_focused(window))
    }

    /// Interrupts the open session's run as pi does: its queued messages
    /// are taken (`clear_queue`) and go back to the composer, then it is
    /// aborted.
    fn interrupt(&mut self, cx: &mut Context<Self>) {
        let Some(s) = self.current_session() else {
            return;
        };
        let composer = self.composer_state();
        self.send_action(
            Action::Abort {
                host: s.host,
                id: s.id,
            },
            Then::RestoreQueue {
                composer,
                dequeue: false,
            },
            cx,
        );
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

    // -- Text size --------------------------------------------------------------

    fn on_text_bigger(&mut self, _: &MakeTextBigger, window: &mut Window, cx: &mut Context<Self>) {
        self.set_text_size(TextSize::global(cx).bigger(), window, cx);
    }

    fn on_text_smaller(
        &mut self,
        _: &MakeTextSmaller,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_text_size(TextSize::global(cx).smaller(), window, cx);
    }

    fn on_text_normal(
        &mut self,
        _: &MakeTextNormalSize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_text_size(TextSize::default(), window, cx);
    }

    /// Sets the text size of the window, remeasures the lists and saves it.
    pub fn set_text_size(&mut self, size: TextSize, window: &mut Window, cx: &mut Context<Self>) {
        if size == TextSize::global(cx) {
            return;
        }
        style::set_text_size(size, cx);
        for entry in self.lists.values() {
            let n = entry.state.item_count();
            if n > 0 {
                entry.state.remeasure_items(0..n);
            }
        }
        self.save_window_state(window, cx);
        window.refresh();
        cx.notify();
    }

    // -- Composer focus -------------------------------------------------------

    /// The composer's state (the first `autofocus` textarea of the
    /// definition), shown or not: the queued messages go back to it even
    /// while a sheet hides it.
    fn composer_state(&self) -> Option<Entity<TextareaState>> {
        let mut textareas = Vec::new();
        collect(
            &self.definition.layout,
            &mut textareas,
            &mut Vec::new(),
            &mut Vec::new(),
        );
        let (id, _) = textareas.into_iter().find(|(_, p)| p.autofocus)?;
        self.inputs.get(&id).cloned()
    }

    /// The composer (the first `autofocus` textarea) while it can take
    /// focus: shown and enabled, with no sheet and no preview open.
    fn composer(&self, cx: &App) -> Option<Entity<TextareaState>> {
        if self.preview.is_some() {
            return None;
        }
        let input = self.input_values(cx);
        let scope = Scope::new(&self.data).with_input(&input);
        if sheet_shown(&self.definition.layout, scope) {
            return None;
        }
        let mut shown = Vec::new();
        shown_textareas(&self.definition.layout, scope, &mut shown);
        let (id, props) = shown.into_iter().find(|(_, p)| p.autofocus)?;
        let disabled = props
            .disabled
            .as_ref()
            .is_some_and(|d| path::condition(d, scope));
        if disabled {
            return None;
        }
        self.inputs.get(&id).cloned()
    }

    /// Gives the composer focus when nothing else should have it: after a
    /// session opened (`focus_pending`), or while focus is on the window
    /// itself (at launch, after a sheet closed, after a click outside text
    /// fields). A focused text field (the Filter, a sheet's field) keeps
    /// it.
    fn keep_composer_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let pending = std::mem::take(&mut self.focus_pending);
        if self.preview.is_some() || self.context_menu.is_some() {
            if !self.focus_handle.is_focused(window) {
                window.focus(&self.focus_handle, cx);
            }
            return;
        }
        // A sheet without a text field (e.g. one the engine's data shows,
        // such as the Stop confirmation) takes the keys from the composer.
        let scope = Scope::new(&self.data);
        if sheet_shown(&self.definition.layout, scope)
            && sheet_textarea(&self.definition.layout, scope).is_none()
        {
            if !self.focus_handle.is_focused(window) {
                window.focus(&self.focus_handle, cx);
            }
            return;
        }
        let idle = self.focus_is_idle(window, cx);
        match self.composer(cx) {
            Some(state) if pending || idle => {
                if !state.read(cx).focus_handle(cx).is_focused(window) {
                    state.update(cx, |s, cx| s.focus(window, cx));
                }
            }
            // Something must hold focus for key bindings (⌘N, Esc) to
            // reach the deck.
            _ if window.focused(cx).is_none() => window.focus(&self.focus_handle, cx),
            _ => {}
        }
    }

    /// Whether focus is somewhere that takes no typing: nowhere, the window
    /// itself (after a click outside text fields or a closed sheet), or
    /// selectable text (a Markdown view focuses itself when clicked). Not in
    /// a text field, menu or other control.
    fn focus_is_idle(&self, window: &Window, cx: &App) -> bool {
        match window.focused(cx) {
            None => true,
            Some(f) if f == self.focus_handle => true,
            Some(_) => window
                .context_stack()
                .last()
                .is_some_and(|c| c.contains(TEXT_VIEW_CONTEXT)),
        }
    }

    /// A printable key typed while focus is not in a text field (see
    /// [`Self::focus_is_idle`]) goes to the composer.
    fn on_key_down(&mut self, e: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let m = &e.keystroke.modifiers;
        if m.control || m.platform || m.function || !self.focus_is_idle(window, cx) {
            return;
        }
        let Some(text) = e
            .keystroke
            .key_char
            .as_deref()
            .filter(|t| !t.is_empty() && !t.chars().any(char::is_control))
        else {
            return;
        };
        let Some(state) = self.composer(cx) else {
            return;
        };
        let text = text.to_owned();
        state.update(cx, |s, cx| {
            s.focus(window, cx);
            s.replace(text, window, cx);
        });
        cx.stop_propagation();
    }

    // -- Readline keys --------------------------------------------------------

    /// The textarea that has focus.
    fn focused_input(&self, window: &Window, cx: &App) -> Option<Entity<TextareaState>> {
        self.inputs
            .values()
            .find(|s| s.read(cx).focus_handle(cx).is_focused(window))
            .cloned()
    }

    /// Cuts the selection, or else `kill`'s range from the cursor, of the
    /// focused textarea into the kill buffer.
    fn kill(&mut self, kill: Kill, window: &mut Window, cx: &mut Context<Self>) {
        let Some(state) = self.focused_input(window, cx) else {
            return cx.propagate();
        };
        let killed = state.update(cx, |s, cx| {
            let text = s.value().to_string();
            let selected = s.selected_range();
            let range = if selected.is_empty() {
                kill_range(&text, s.cursor(), kill)
            } else {
                selected
            };
            if range.is_empty() {
                return None;
            }
            let killed = text.get(range.clone())?.to_owned();
            s.set_selected_range(range, cx);
            s.replace("", window, cx);
            Some(killed)
        });
        if let Some(k) = killed {
            self.kill_buffer = k;
        }
    }

    fn on_kill_to_end(&mut self, _: &KillToEndOfLine, window: &mut Window, cx: &mut Context<Self>) {
        self.kill(Kill::ToLineEnd, window, cx);
    }

    fn on_kill_to_start(
        &mut self,
        _: &KillToStartOfLine,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.kill(Kill::ToLineStart, window, cx);
    }

    fn on_kill_word(&mut self, _: &KillWordBackward, window: &mut Window, cx: &mut Context<Self>) {
        self.kill(Kill::WordBackward, window, cx);
    }

    fn on_yank(&mut self, _: &Yank, window: &mut Window, cx: &mut Context<Self>) {
        let Some(state) = self.focused_input(window, cx) else {
            return cx.propagate();
        };
        if self.kill_buffer.is_empty() {
            return;
        }
        let text = self.kill_buffer.clone();
        state.update(cx, |s, cx| s.replace(text, window, cx));
    }

    // -- Dropped files --------------------------------------------------------

    /// Inserts `paths` into the textarea `input` at its cursor (replacing
    /// its selection), as words for a shell, and focuses it. Nothing
    /// happens while it is hidden or disabled.
    pub fn drop_paths(
        &mut self,
        input: &str,
        paths: &[PathBuf],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if paths.is_empty() || self.preview.is_some() {
            return;
        }
        let values = self.input_values(cx);
        let scope = Scope::new(&self.data).with_input(&values);
        let mut shown = Vec::new();
        shown_textareas(&self.definition.layout, scope, &mut shown);
        let Some((_, props)) = shown.into_iter().find(|(id, _)| id == input) else {
            return;
        };
        if props
            .disabled
            .as_ref()
            .is_some_and(|d| path::condition(d, scope))
        {
            return;
        }
        let Some(state) = self.inputs.get(input).cloned() else {
            return;
        };
        let words = paths_text(paths);
        state.update(cx, |s, cx| {
            let text = s.value();
            let start = s.selected_range().start;
            let after_word = text[..start.min(text.len())]
                .chars()
                .next_back()
                .is_some_and(|c| !c.is_whitespace());
            let insert = if after_word {
                format!(" {words} ")
            } else {
                format!("{words} ")
            };
            s.focus(window, cx);
            s.replace(insert, window, cx);
        });
        cx.notify();
    }

    // -- Image preview --------------------------------------------------------

    /// Opens the preview sheet on `image` (`size` in pixels, when known).
    pub fn open_preview(
        &mut self,
        image: Arc<Image>,
        size: Option<(f32, f32)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.preview = Some(Preview { image, size });
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    /// Closes the preview sheet; the composer gets focus again.
    pub fn close_preview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.preview.take().is_some() {
            window.focus(&self.focus_handle, cx);
            cx.notify();
        }
    }

    #[cfg(test)]
    pub fn preview_open(&self) -> bool {
        self.preview.is_some()
    }

    /// The preview sheet: the image as large as fits the window, its aspect
    /// kept, over a dimmed backdrop.
    /// A click outside the image, the close button or Esc closes it.
    fn render_preview(&self, p: &Preview, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        const MARGIN: f32 = 48.;
        let pal = *Palette::global(cx);
        let viewport = window.viewport_size();
        let (max_w, max_h) = (
            (f32::from(viewport.width) - 2. * MARGIN).max(40.),
            (f32::from(viewport.height) - 2. * MARGIN).max(40.),
        );
        let image = img(p.image.clone()).rounded(px(style::RADIUS));
        let image = match p.size {
            Some((w, h)) if w > 0. && h > 0. => {
                let scale = (max_w / w).min(max_h / h);
                image.w(px(w * scale)).h(px(h * scale))
            }
            _ => image
                .max_w(px(max_w))
                .max_h(px(max_h))
                .object_fit(ObjectFit::Contain),
        };
        let close = cx.listener(|v, _: &ClickEvent, window, cx| v.close_preview(window, cx));
        let close_button = div()
            .id("image-preview-close")
            .absolute()
            .top(px(16.))
            .right(px(16.))
            .size(px(28.))
            .flex()
            .items_center()
            .justify_center()
            .rounded_full()
            .bg(pal.window)
            .border_1()
            .border_color(pal.separator)
            .shadow_sm()
            .cursor_pointer()
            .child(
                Icon::new(IconName::Close)
                    .with_size(px(14.))
                    .text_color(pal.secondary),
            )
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|v, _: &ClickEvent, window, cx| {
                cx.stop_propagation();
                v.close_preview(window, cx)
            }))
            .test_support();
        div()
            .id("image-preview")
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .bg(hsla(0., 0., 0., 0.55))
            // Not a window move or a text selection under the sheet.
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(close)
            .child(
                div()
                    .id("image-preview-image")
                    .shadow_lg()
                    .on_click(|_, _, cx| cx.stop_propagation())
                    .child(image),
            )
            .child(close_button)
            .test_support()
            .into_any_element()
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
                    // ⇧Return (and ⌥Return) inserted a line break: GPUI Kit
                    // reports the press all the same.
                    InputEvent::PressEnter { shift: false, .. } => {
                        view.submit(&input_id, window, cx)
                    }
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
            scale: TextSize::global(cx).scale(),
            selectable: true,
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

/// What ⌃K, ⌃U and ⌃W cut.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kill {
    /// To the end of the line; the line break when at the end.
    ToLineEnd,
    /// To the start of the line; the line break before when at the start.
    ToLineStart,
    /// The word before the cursor and the spaces after it (readline's
    /// `unix-word-rubout`: words are separated by whitespace).
    WordBackward,
}

/// The byte range of `text` that `kill` cuts with the cursor at `cursor`.
fn kill_range(text: &str, cursor: usize, kill: Kill) -> Range<usize> {
    let mut cursor = cursor.min(text.len());
    while !text.is_char_boundary(cursor) {
        cursor -= 1;
    }
    match kill {
        Kill::ToLineEnd => {
            let end = text[cursor..].find('\n').map_or(text.len(), |i| cursor + i);
            if end == cursor && cursor < text.len() {
                cursor..cursor + 1
            } else {
                cursor..end
            }
        }
        Kill::ToLineStart => {
            let start = text[..cursor].rfind('\n').map_or(0, |i| i + 1);
            if start == cursor && cursor > 0 {
                cursor - 1..cursor
            } else {
                start..cursor
            }
        }
        Kill::WordBackward => {
            let word_end = text[..cursor].trim_end().len();
            let start = text[..word_end]
                .char_indices()
                .rev()
                .find(|(_, c)| c.is_whitespace())
                .map_or(0, |(i, c)| i + c.len_utf8());
            start..cursor
        }
    }
}

/// Dropped files as text for the composer: absolute paths separated by
/// spaces, each quoted for a shell when it needs to be (as pi's terminal
/// interface receives dropped files).
fn paths_text(paths: &[PathBuf]) -> String {
    paths
        .iter()
        .map(|p| shell_word(&p.to_string_lossy()))
        .collect::<Vec<_>>()
        .join(" ")
}

/// `s` as one shell word: as is when it has no whitespace or shell
/// metacharacters, else in single quotes.
fn shell_word(s: &str) -> String {
    const SPECIAL: &str = "'\"\\$`!*?[](){}<>|&;";
    if !s.is_empty() && !s.chars().any(|c| c.is_whitespace() || SPECIAL.contains(c)) {
        return s.to_owned();
    }
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// Whether `node` and its ancestors (the caller checked those) are shown.
fn node_shown(node: &Node, scope: Scope<'_>) -> bool {
    node.visible
        .as_ref()
        .is_none_or(|c| path::condition(c, scope))
}

/// Whether a `sheet` node of the layout is shown.
fn sheet_shown(node: &Node, scope: Scope<'_>) -> bool {
    if !node_shown(node, scope) {
        return false;
    }
    matches!(node.kind, NodeKind::Sheet(_)) || node.children.iter().any(|c| sheet_shown(c, scope))
}

/// The textareas of the layout that are shown (with every ancestor), in
/// layout order.
fn shown_textareas(node: &Node, scope: Scope<'_>, out: &mut Vec<(String, TextareaProps)>) {
    if !node_shown(node, scope) {
        return;
    }
    if let NodeKind::Textarea(p) = &node.kind {
        out.push((node.id.clone(), p.clone()));
    }
    for c in &node.children {
        shown_textareas(c, scope, out);
    }
}

/// The `dismiss` action of the first `sheet` node shown in `scope`.
fn sheet_dismiss(node: &Node, scope: Scope<'_>) -> Option<ActionProp> {
    if !node_shown(node, scope) {
        return None;
    }
    if let NodeKind::Sheet(p) = &node.kind {
        return p.dismiss.clone();
    }
    node.children.iter().find_map(|c| sheet_dismiss(c, scope))
}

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
/// The texts an `abort` or `dequeue` reply says were taken from the
/// queue: steering, then follow-up messages.
fn queued_texts(reply: &Value) -> Vec<String> {
    ["steering", "follow_up"]
        .iter()
        .filter_map(|k| reply[*k].as_array())
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

/// The composer's text with the queued messages put back, as pi's TUI
/// does: the messages, then the text it held, separated by blank lines
/// (blank parts dropped).
fn restored_text(queued: &[String], current: &str) -> String {
    let queued = queued.join("\n\n");
    [queued.as_str(), current]
        .into_iter()
        .filter(|t| !t.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// The position after the last character of `text`.
fn text_end(text: &str) -> Position {
    let line = text.matches('\n').count();
    let last = text.rsplit('\n').next().unwrap_or_default();
    Position::new(line as u32, last.chars().count() as u32)
}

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
        self.keep_composer_focus(window, cx);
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
            .key_context(if self.context_menu.is_some() {
                "Deck ContextMenuOpen"
            } else {
                "Deck"
            })
            .on_action(cx.listener(Self::on_new_session_sheet))
            .on_action(cx.listener(Self::on_dismiss))
            .on_action(cx.listener(Self::on_abort_run))
            .on_action(cx.listener(Self::on_dequeue_messages))
            .on_action(cx.listener(Self::on_focus_filter))
            .on_action(cx.listener(Self::on_text_bigger))
            .on_action(cx.listener(Self::on_text_smaller))
            .on_action(cx.listener(Self::on_text_normal))
            .on_action(cx.listener(Self::on_kill_to_end))
            .on_action(cx.listener(Self::on_kill_to_start))
            .on_action(cx.listener(Self::on_kill_word))
            .on_action(cx.listener(Self::on_yank))
            .on_action(cx.listener(|v, _: &MenuDown, w, cx| {
                v.menu_key("down", w, cx);
            }))
            .on_action(cx.listener(|v, _: &MenuUp, w, cx| {
                v.menu_key("up", w, cx);
            }))
            .on_action(cx.listener(|v, _: &MenuConfirm, w, cx| {
                v.menu_key("enter", w, cx);
            }))
            .on_key_down(cx.listener(Self::on_key_down))
            // After a click or a drag, see where focus went (a click outside
            // text fields gives it back to the composer).
            .capture_any_mouse_up(cx.listener(|_, _: &MouseUpEvent, _, cx| cx.notify()))
            // A text field passes on the Return that submits it (it reports
            // the press as `PressEnter`); taken here, so the key is not
            // inserted as text as well.
            .on_action(|_: &Enter, _, _| {})
            .font_family(UI_FONT)
            .text_size(px(13. * env.scale))
            .text_color(p.label)
            .child(render_node(&self.definition.layout, &env, cx))
            .children(
                self.preview
                    .as_ref()
                    .map(|preview| self.render_preview(preview, window, cx)),
            )
            .children(
                self.context_menu
                    .as_ref()
                    .map(|m| menu::render(m, &env, cx)),
            )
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
