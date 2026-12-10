//! The session window: state, actions, and the definition interpreter.

use std::collections::HashMap;
use std::rc::Rc;

use futures::channel::mpsc::UnboundedSender;
use gpui_kit::component::bubble::{Bubble, BubbleVariant};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{InputEvent, Textarea, TextareaState};
use gpui_kit::component::message::MessageAlignment;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::text::TextView;
use gpui_kit::component::{ActiveTheme as _, Disableable as _};
use gpui_kit::*;
use pi_deck_core::protocol::{StreamingBehavior, command};
use pi_deck_core::reducer::{NoticeLevel, Transcript};
use pi_deck_core::sync::Update;
use pi_deck_core::ui::path::{self, Scope};
use pi_deck_core::ui::{
    ActionSpec, Align, BubbleSide, ButtonVariant, ContainerProps, Definition, Issue, Justify, Node,
    NodeKind, Template, TextSize, Tone, Weight, select_template,
};
use serde_json::{Value, json};

/// Session connection info shown through `$.session`.
#[derive(Debug, Clone, Default)]
pub struct SessionInfo {
    pub host: String,
    pub id: String,
    pub status: String,
    pub offset: u64,
}

pub struct DeckView {
    definition: Rc<Definition>,
    ui_errors: Vec<Issue>,
    session: SessionInfo,
    transcript: Transcript,
    data: Rc<Value>,
    commands: Option<UnboundedSender<Value>>,
    inputs: Rc<HashMap<String, Entity<TextareaState>>>,
    lists: HashMap<String, ListEntry>,
    focus_on_first_render: bool,
    _subscriptions: Vec<Subscription>,
}

struct ListEntry {
    state: ListState,
    items: Rc<Vec<Value>>,
}

impl DeckView {
    pub fn new(
        definition: Definition,
        session: SessionInfo,
        transcript: Transcript,
        commands: Option<UnboundedSender<Value>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut view = Self {
            definition: Rc::new(definition),
            ui_errors: Vec::new(),
            session,
            transcript,
            data: Rc::new(Value::Null),
            commands,
            inputs: Rc::new(HashMap::new()),
            lists: HashMap::new(),
            focus_on_first_render: true,
            _subscriptions: Vec::new(),
        };
        view.sync_widgets(window, cx);
        view.refresh_data();
        view
    }

    #[cfg(test)]
    pub fn data(&self) -> &Value {
        &self.data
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
        self.refresh_data();
        cx.notify();
    }

    /// Keeps the last good definition and shows the errors.
    pub fn set_ui_errors(&mut self, errors: Vec<Issue>, cx: &mut Context<Self>) {
        self.ui_errors = errors;
        self.refresh_data();
        cx.notify();
    }

    /// Applies a batch of session updates.
    pub fn apply_updates(&mut self, updates: Vec<Update>, cx: &mut Context<Self>) {
        for u in &updates {
            match u {
                Update::Reset { .. } => self.session.status = "live".into(),
                Update::Exited(_) => self.session.status = "exited".into(),
                Update::Offset(o) => self.session.offset = *o,
                Update::Notice { text, .. } if text.starts_with("reconnecting") => {
                    self.session.status = "reconnecting".into()
                }
                Update::Line(_) if self.session.status == "reconnecting" => {
                    self.session.status = "live".into()
                }
                _ => {}
            }
            u.apply_to(&mut self.transcript);
        }
        self.refresh_data();
        cx.notify();
    }

    /// Creates textarea states and list states for nodes that need them.
    fn sync_widgets(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut textareas = Vec::new();
        let mut lists = Vec::new();
        collect(&self.definition.layout, &mut textareas, &mut lists);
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

    fn input_values(&self, cx: &App) -> Value {
        Value::Object(
            self.inputs
                .iter()
                .map(|(k, v)| (k.clone(), json!(v.read(cx).value().to_string())))
                .collect(),
        )
    }

    /// Rebuilds the data model and updates list states.
    fn refresh_data(&mut self) {
        let ui_status = if self.ui_errors.is_empty() {
            "ok"
        } else {
            "error"
        };
        let data = json!({
            "session": {
                "host": self.session.host,
                "id": self.session.id,
                "status": self.session.status,
                "offset": self.session.offset,
            },
            "current": self.transcript.to_value(),
            // Filled at render time from the textarea states.
            "input": {},
            "sessions": [],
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

    fn send(&mut self, cmd: Value) {
        match &self.commands {
            Some(tx) if tx.unbounded_send(cmd).is_ok() => {}
            _ => self
                .transcript
                .push_notice(NoticeLevel::Warning, "not connected: command not sent"),
        }
    }

    fn submit(&mut self, input_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let mut action = None;
        let mut textareas = Vec::new();
        collect(&self.definition.layout, &mut textareas, &mut Vec::new());
        if let Some((_, props)) = textareas.iter().find(|(id, _)| id == input_id) {
            action = props.submit.clone();
        }
        if let Some(a) = action {
            self.run_action(&a, Some(input_id), None, window, cx);
        }
    }

    /// Runs a named action from the definition.
    pub fn run_action(
        &mut self,
        action: &ActionSpec,
        default_input: Option<&str>,
        item: Option<&Value>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match action.name() {
            "send_prompt" => {
                let Some(id) = action.input().or(default_input) else {
                    self.transcript
                        .push_notice(NoticeLevel::Warning, "send_prompt: no input textarea");
                    return self.finish(cx);
                };
                let Some(state) = self.inputs.get(id).cloned() else {
                    self.transcript.push_notice(
                        NoticeLevel::Warning,
                        format!("send_prompt: no textarea `{id}`"),
                    );
                    return self.finish(cx);
                };
                let text = state.read(cx).value().to_string();
                if text.trim().is_empty() {
                    return;
                }
                let behavior = self
                    .transcript
                    .streaming
                    .then_some(StreamingBehavior::Steer);
                self.send(command::prompt(&text, behavior));
                state.update(cx, |s, cx| s.set_value("", window, cx));
            }
            "abort" => self.send(command::abort()),
            "send_rpc" => {
                if let Some(rpc) = action.rpc() {
                    let mut data = (*self.data).clone();
                    data["input"] = self.input_values(cx);
                    let mut scope = Scope::new(&data);
                    if let Some(item) = item {
                        scope = scope.with_item(item);
                    }
                    self.send(path::interpolate_value(rpc, scope));
                }
            }
            other => self.transcript.push_notice(
                NoticeLevel::Info,
                format!("action `{other}` is not available yet"),
            ),
        }
        self.finish(cx);
    }

    fn finish(&mut self, cx: &mut Context<Self>) {
        self.refresh_data();
        cx.notify();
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
            templates: Rc::new(self.definition.templates.clone()),
            lists: Rc::new(
                self.lists
                    .iter()
                    .map(|(k, v)| (k.clone(), (v.state.clone(), v.items.clone())))
                    .collect(),
            ),
        }
    }
}

fn collect(
    node: &Node,
    textareas: &mut Vec<(String, pi_deck_core::ui::TextareaProps)>,
    lists: &mut Vec<(String, bool)>,
) {
    match &node.kind {
        NodeKind::Textarea(p) => textareas.push((node.id.clone(), p.clone())),
        NodeKind::VirtualList(p) => lists.push((node.id.clone(), p.follow_tail)),
        _ => {}
    }
    for c in &node.children {
        collect(c, textareas, lists);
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
        if self.focus_on_first_render {
            self.focus_on_first_render = false;
            if let Some(first) = self.inputs.values().next() {
                first.update(cx, |s, cx| s.focus(window, cx));
            }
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

// ---------------------------------------------------------------------------
// Interpreter

/// A list state and the items it was last synced to.
type ListSnapshot = (ListState, Rc<Vec<Value>>);

/// Everything a node needs to render. Cheap to clone.
#[derive(Clone)]
struct Env {
    data: Rc<Value>,
    item: Option<Rc<Value>>,
    /// Element-id prefix (per list item).
    prefix: SharedString,
    view: Option<WeakEntity<DeckView>>,
    inputs: Rc<HashMap<String, Entity<TextareaState>>>,
    templates: Rc<Vec<Template>>,
    lists: Rc<HashMap<String, ListSnapshot>>,
}

impl Env {
    fn scope(&self) -> Scope<'_> {
        let s = Scope::new(&self.data);
        match &self.item {
            Some(i) => s.with_item(i),
            None => s,
        }
    }
    fn text(&self, template: &str) -> String {
        path::interpolate(template, self.scope())
    }
    fn element_id(&self, id: &str) -> SharedString {
        format!("{}{}", self.prefix, id).into()
    }
}

fn tone_color(tone: Tone, cx: &App) -> Hsla {
    let t = cx.theme();
    match tone {
        Tone::Default => t.foreground,
        Tone::Muted => t.muted_foreground,
        Tone::Accent => t.primary,
        Tone::Success => t.success,
        Tone::Warning => t.warning,
        Tone::Danger => t.danger,
    }
}

fn tone_background(tone: Tone, cx: &App) -> Hsla {
    let t = cx.theme();
    match tone {
        Tone::Default => t.background,
        Tone::Muted => t.muted,
        Tone::Accent => t.accent,
        Tone::Success => t.success.opacity(0.15),
        Tone::Warning => t.warning.opacity(0.15),
        Tone::Danger => t.danger.opacity(0.15),
    }
}

fn container(base: Div, props: &ContainerProps, cx: &App) -> Div {
    let mut d = base;
    if let Some(g) = props.gap {
        d = d.gap(px(g));
    }
    if let Some(p) = props.padding {
        d = d.p(px(p));
    }
    if props.grow {
        d = d.flex_1().min_h_0().min_w_0();
    }
    d = match props.align {
        Some(Align::Start) => d.items_start(),
        Some(Align::Center) => d.items_center(),
        Some(Align::End) => d.items_end(),
        Some(Align::Stretch) | None => d,
    };
    d = match props.justify {
        Some(Justify::Start) => d.justify_start(),
        Some(Justify::Center) => d.justify_center(),
        Some(Justify::End) => d.justify_end(),
        Some(Justify::Between) => d.justify_between(),
        None => d,
    };
    if props.border {
        d = d.border_1().border_color(cx.theme().border);
    }
    if let Some(bg) = props.background {
        d = d.bg(tone_background(bg, cx));
    }
    d
}

fn children(node: &Node, env: &Env, cx: &App) -> Vec<AnyElement> {
    node.children
        .iter()
        .map(|c| render_node(c, env, cx))
        .collect()
}

fn pretty_json(v: &Value, max_lines: Option<u32>) -> String {
    let text = serde_json::to_string_pretty(v).unwrap_or_default();
    match max_lines {
        Some(max) => {
            let lines: Vec<&str> = text.lines().collect();
            let max = max as usize;
            if lines.len() > max {
                format!(
                    "{}\n… ({} more lines)",
                    lines[..max].join("\n"),
                    lines.len() - max
                )
            } else {
                text
            }
        }
        None => text,
    }
}

fn raw_json(v: &Value, max_lines: Option<u32>, cx: &App) -> AnyElement {
    let t = cx.theme();
    div()
        .font_family(t.mono_font_family.clone())
        .text_xs()
        .text_color(t.muted_foreground)
        .bg(t.muted)
        .rounded(px(4.))
        .p(px(6.))
        .child(pretty_json(v, max_lines))
        .into_any_element()
}

fn render_node(node: &Node, env: &Env, cx: &App) -> AnyElement {
    if let Some(cond) = &node.visible
        && !path::condition(cond, env.scope())
    {
        return div().into_any_element();
    }
    let theme = cx.theme();
    match &node.kind {
        NodeKind::Row(p) => container(div().flex().flex_row(), p, cx)
            .children(children(node, env, cx))
            .into_any_element(),
        NodeKind::Column(p) => container(div().flex().flex_col(), p, cx)
            .children(children(node, env, cx))
            .into_any_element(),
        NodeKind::Scroll(p) => container(div().flex().flex_col(), p, cx)
            .id(env.element_id(&node.id))
            .overflow_y_scroll()
            .children(children(node, env, cx))
            .into_any_element(),
        NodeKind::Bubble(p) => {
            let variant = match p.tone {
                Some(Tone::Accent) => BubbleVariant::Filled,
                Some(Tone::Muted) => BubbleVariant::Muted,
                Some(Tone::Danger) => BubbleVariant::Destructive,
                Some(Tone::Default) => BubbleVariant::Outline,
                Some(Tone::Success) | Some(Tone::Warning) => BubbleVariant::Tinted,
                None => BubbleVariant::Secondary,
            };
            let alignment = match p.side {
                BubbleSide::Start => MessageAlignment::Start,
                BubbleSide::End => MessageAlignment::End,
            };
            Bubble::new()
                .alignment(alignment)
                .with_variant(variant)
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(p.gap.unwrap_or(4.)))
                        .children(children(node, env, cx)),
                )
                .into_any_element()
        }
        NodeKind::Text(p) => {
            let mut d = div().child(env.text(&p.text));
            d = match p.size {
                Some(TextSize::Xs) => d.text_xs(),
                Some(TextSize::Sm) => d.text_sm(),
                Some(TextSize::Md) | None => d,
                Some(TextSize::Lg) => d.text_lg(),
                Some(TextSize::Xl) => d.text_xl(),
            };
            if let Some(c) = p.color {
                d = d.text_color(tone_color(c, cx));
            }
            d = match p.weight {
                Some(Weight::Medium) => d.font_weight(FontWeight::MEDIUM),
                Some(Weight::Bold) => d.font_weight(FontWeight::BOLD),
                _ => d,
            };
            if p.italic {
                d = d.italic();
            }
            if p.mono {
                d = d.font_family(theme.mono_font_family.clone());
            }
            d.into_any_element()
        }
        NodeKind::Markdown(p) => TextView::markdown(env.element_id(&node.id), env.text(&p.text))
            .selectable(true)
            .into_any_element(),
        NodeKind::Badge(p) => {
            let tag = match p.tone {
                Some(Tone::Accent) => Tag::primary(),
                Some(Tone::Danger) => Tag::danger(),
                Some(Tone::Warning) => Tag::warning(),
                Some(Tone::Success) => Tag::success(),
                Some(Tone::Muted) => Tag::secondary().outline(),
                Some(Tone::Default) | None => Tag::secondary(),
            };
            tag.child(env.text(&p.text)).into_any_element()
        }
        NodeKind::RawJson(p) => raw_json(path::eval(&p.value, env.scope()), p.max_lines, cx),
        NodeKind::Textarea(p) => match (env.item.is_none(), env.inputs.get(&node.id)) {
            (true, Some(state)) => {
                let mut d = div().child(Textarea::new(state));
                if p.grow {
                    d = d.flex_1().min_w_0();
                }
                d.into_any_element()
            }
            _ => unsupported("textarea", "only in the main layout", cx),
        },
        NodeKind::Button(p) => {
            let mut b = Button::new(env.element_id(&node.id)).label(env.text(&p.label));
            b = match p.variant {
                Some(ButtonVariant::Primary) => b.primary(),
                Some(ButtonVariant::Danger) => b.danger(),
                Some(ButtonVariant::Ghost) => b.ghost(),
                Some(ButtonVariant::Secondary) | None => b,
            };
            if let Some(d) = &p.disabled {
                b = b.disabled(path::condition(d, env.scope()));
            }
            let action = p.action.clone();
            let item = env.item.clone();
            if let Some(view) = env.view.clone() {
                b = b.on_click(move |_, window, cx| {
                    let _ = view.update(cx, |v, cx| {
                        v.run_action(&action, None, item.as_deref(), window, cx)
                    });
                });
            }
            b.into_any_element()
        }
        NodeKind::VirtualList(p) => {
            let Some((state, items)) = env.lists.get(&node.id).cloned() else {
                return unsupported("virtual_list", "no list state", cx);
            };
            let item_env = env.clone();
            let gap = p.gap.unwrap_or(0.);
            let padding = p.padding.unwrap_or(0.);
            let l = list(state, move |ix, _window, cx| {
                let Some(item) = items.get(ix) else {
                    return div().into_any_element();
                };
                let mut env = item_env.clone();
                let key = item.get("key").map(|k| k.to_string()).unwrap_or_default();
                env.prefix = format!("item-{key}-").into();
                env.item = Some(Rc::new(item.clone()));
                let body = match select_template(&env.templates, item, &env.data) {
                    Some(t) => render_node(&t.layout, &env, cx),
                    None => raw_json(item, Some(20), cx),
                };
                div()
                    .px(px(padding))
                    .pt(px(if ix == 0 { padding } else { gap / 2. }))
                    .pb(px(gap / 2.))
                    .child(body)
                    .into_any_element()
            })
            .size_full();
            let mut d = div().relative().child(l);
            if p.grow {
                d = d.flex_1().min_h_0();
            }
            d.into_any_element()
        }
        NodeKind::Select(_) => unsupported("select", "not implemented", cx),
        NodeKind::Pressable(_) => unsupported("pressable", "not implemented", cx),
        NodeKind::Unsupported { type_name, reason } => unsupported(type_name, reason, cx),
    }
}

fn unsupported(type_name: &str, reason: &str, cx: &App) -> AnyElement {
    let t = cx.theme();
    div()
        .border_1()
        .border_dashed()
        .border_color(t.warning)
        .text_color(t.warning)
        .text_xs()
        .p(px(4.))
        .child(format!("unsupported: {type_name} ({reason})"))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::{DeckView, SessionInfo};
    use gpui_kit::TestAppContext;
    use pi_deck_core::protocol::Line;
    use pi_deck_core::reducer::Transcript;
    use pi_deck_core::sync::Update;
    use serde_json::json;

    fn line(v: serde_json::Value) -> Update {
        Update::Line(Line::parse(v.to_string().as_bytes()))
    }

    #[gpui_kit::test]
    fn feeding_records_updates_the_view_model(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let (view, cx) = cx.add_window_view(|window, cx| {
            DeckView::new(
                crate::definition::builtin(),
                SessionInfo {
                    host: "local".into(),
                    id: "s1".into(),
                    status: "connecting".into(),
                    offset: 0,
                },
                Transcript::new(),
                None,
                window,
                cx,
            )
        });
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
            assert_eq!(d["session"]["offset"], 123);
            assert_eq!(d["current"]["streaming"], true);
            let items = d["current"]["items"].as_array().unwrap();
            assert_eq!(items[0]["text"], "hello");
            assert_eq!(items[1]["kind"], "assistant");
            assert_eq!(items[1]["text"], "Hi there");
            assert_eq!(items[1]["placeholder"], true);
            // The transcript list tracks the item count.
            assert_eq!(v.lists["transcript"].state.item_count(), 2);
        });
    }
}
