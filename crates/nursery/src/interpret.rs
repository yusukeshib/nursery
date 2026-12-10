//! The definition interpreter: turns definition nodes into GPUI elements.

use std::collections::HashMap;
use std::rc::Rc;

use gpui_kit::component::bubble::{Bubble, BubbleVariant};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::collapsible::Collapsible;
use gpui_kit::component::input::{Textarea, TextareaState};
use gpui_kit::component::message::MessageAlignment;
use gpui_kit::component::select::Select;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::text::TextView;
use gpui_kit::component::{ActiveTheme as _, Disableable as _};
use gpui_kit::component::{Icon, IconName, Sizable as _};
use gpui_kit::*;
use nursery_core::ui::path::{self, Scope};
use nursery_core::ui::{
    ActionSpec, Align, BubbleSide, ButtonVariant, CollapsibleProps, ContainerProps, Direction,
    Justify, Node, NodeKind, Template, TextSize, Tone, Weight, markdown, select_template,
};
use serde_json::Value;

use crate::deck::{DeckView, OptionSelect};

/// A list state and the items it was last synced to.
pub type ListSnapshot = (ListState, Rc<Vec<Value>>);

/// Everything a node needs to render. Cheap to clone.
#[derive(Clone)]
pub struct Env {
    pub data: Rc<Value>,
    /// Live input values (`$.input`), kept apart from `data` so rendering
    /// does not copy the data model.
    pub input: Rc<Value>,
    pub item: Option<Rc<Value>>,
    /// Element-id prefix (per list item).
    pub prefix: SharedString,
    pub view: Option<WeakEntity<DeckView>>,
    pub inputs: Rc<HashMap<String, Entity<TextareaState>>>,
    pub selects: Rc<HashMap<String, Entity<OptionSelect>>>,
    pub templates: Rc<Vec<Template>>,
    pub lists: Rc<HashMap<String, ListSnapshot>>,
    /// Collapsibles the user toggled: element id → open.
    pub expanded: Rc<HashMap<SharedString, bool>>,
    /// The virtual list and index of the item being rendered.
    pub list_item: Option<(SharedString, usize)>,
}

impl Env {
    fn scope(&self) -> Scope<'_> {
        let s = Scope::new(&self.data).with_input(&self.input);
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
    /// A click handler running `action` with this node's `item`.
    fn on_action(
        &self,
        action: &ActionSpec,
    ) -> Option<impl Fn(&ClickEvent, &mut Window, &mut App) + 'static> {
        let view = self.view.clone()?;
        let action = action.clone();
        let item = self.item.clone();
        Some(move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
            let _ = view.update(cx, |v, cx| {
                v.run_action(&action, None, item.as_deref(), window, cx)
            });
        })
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
    if let Some(w) = props.width {
        d = d.w(px(w)).flex_none().min_h_0();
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

/// Whether `node` is shown (its `visible` condition holds, if any).
fn shown(node: &Node, env: &Env) -> bool {
    node.visible
        .as_ref()
        .is_none_or(|cond| path::condition(cond, env.scope()))
}

/// The visible children (hidden ones take no space, not even a gap).
fn children(node: &Node, env: &Env, cx: &App) -> Vec<AnyElement> {
    node.children
        .iter()
        .filter(|c| shown(c, env))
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

/// A collapsible block: `header` always, `body` while open. Clicking the
/// header toggles the open state kept by the view under `key`.
fn collapsible(
    key: SharedString,
    open: bool,
    props: &CollapsibleProps,
    header: AnyElement,
    body: impl FnOnce() -> Vec<AnyElement>,
    env: &Env,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let icon = if open {
        IconName::ChevronDown
    } else {
        IconName::ChevronRight
    };
    let mut head = div()
        .id(SharedString::from(format!("{key}-toggle")))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(4.))
        .cursor_pointer()
        .child(Icon::new(icon).xsmall().text_color(theme.muted_foreground))
        .child(div().flex_1().min_w_0().child(header));
    if let Some(view) = env.view.clone() {
        let list_item = env.list_item.clone();
        head = head.on_click(move |_: &ClickEvent, _window: &mut Window, cx: &mut App| {
            let _ = view.update(cx, |v, cx| {
                v.set_expanded(key.clone(), !open, list_item.clone(), cx)
            });
        });
    }
    let mut c = Collapsible::new().open(open).child(head.test_support());
    if open {
        for b in body() {
            c = c.content(b);
        }
    }
    if let Some(g) = props.gap {
        c = c.gap(px(g));
    }
    if let Some(p) = props.padding {
        c = c.p(px(p));
    }
    if props.border {
        let color = props
            .tone
            .map_or(theme.border, |t| tone_color(t, cx).opacity(0.6));
        c = c.border_1().border_color(color).rounded(px(6.));
    }
    if let Some(bg) = props.background {
        c = c.bg(tone_background(bg, cx));
    }
    c.into_any_element()
}

/// Items without a template: a collapsed raw-JSON row.
fn untemplated(item: &Value, env: &Env, cx: &App) -> AnyElement {
    let kind = item.get("kind").and_then(Value::as_str).unwrap_or("item");
    let key = env.element_id("untemplated");
    let open = env.expanded.get(&key).copied().unwrap_or(false);
    let t = cx.theme();
    let header = div()
        .flex()
        .flex_row()
        .gap(px(6.))
        .items_center()
        .child(Tag::warning().child(kind.to_owned()))
        .child(
            div()
                .text_sm()
                .text_color(t.muted_foreground)
                .child("no template"),
        )
        .into_any_element();
    let props = CollapsibleProps {
        gap: Some(4.),
        padding: Some(6.),
        border: true,
        ..Default::default()
    };
    collapsible(
        key,
        open,
        &props,
        header,
        || vec![raw_json(item, Some(40), cx)],
        env,
        cx,
    )
}

/// Element-id fragment for a list item: its `key` (strings without quotes).
fn item_key(item: &Value) -> String {
    match item.get("key") {
        Some(Value::String(s)) => s.clone(),
        Some(k) => k.to_string(),
        None => String::new(),
    }
}

pub fn render_node(node: &Node, env: &Env, cx: &App) -> AnyElement {
    if !shown(node, env) {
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
        NodeKind::Pressable(p) => {
            let base = match p.direction {
                Some(Direction::Row) => div().flex().flex_row(),
                Some(Direction::Column) | None => div().flex().flex_col(),
            };
            let selected = p
                .selected
                .as_ref()
                .is_some_and(|s| path::condition(s, env.scope()));
            let (bg, border) = if selected {
                (theme.list_active, theme.list_active_border)
            } else {
                (gpui_kit::transparent_black(), gpui_kit::transparent_black())
            };
            let hover = theme.list_hover;
            let mut d = container(base, &p.container(), cx)
                .rounded(px(6.))
                .border_1()
                .border_color(border)
                .bg(bg)
                .cursor_pointer()
                .id(env.element_id(&node.id));
            if !selected {
                d = d.hover(move |s| s.bg(hover));
            }
            if let Some(handler) = env.on_action(&p.action) {
                d = d.on_click(handler);
            }
            // Observed, so in-process drivers and tests can find it by id.
            d.children(children(node, env, cx))
                .test_support()
                .into_any_element()
        }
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
        NodeKind::Markdown(p) => {
            let text = env.text(&p.text);
            let text = if p.breaks {
                markdown::hard_breaks(&text)
            } else {
                text
            };
            TextView::markdown(env.element_id(&node.id), text)
                .selectable(true)
                .into_any_element()
        }
        NodeKind::Collapsible(p) => {
            let key = env.element_id(&node.id);
            let open = env.expanded.get(&key).copied().unwrap_or_else(|| {
                p.open
                    .as_ref()
                    .is_some_and(|c| path::condition(c, env.scope()))
            });
            let mut kids = node.children.iter();
            let header = match kids.next() {
                Some(h) => render_node(h, env, cx),
                None => div().into_any_element(),
            };
            collapsible(
                key,
                open,
                p,
                header,
                || {
                    kids.filter(|c| shown(c, env))
                        .map(|c| render_node(c, env, cx))
                        .collect()
                },
                env,
                cx,
            )
        }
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
                let disabled = p
                    .disabled
                    .as_ref()
                    .is_some_and(|d| path::condition(d, env.scope()));
                let mut d = div().child(Textarea::new(state).disabled(disabled));
                if p.grow {
                    d = d.flex_1().min_w_0();
                }
                d.into_any_element()
            }
            _ => unsupported("textarea", "only in the main layout", cx),
        },
        NodeKind::Select(p) => match (env.item.is_none(), env.selects.get(&node.id)) {
            (true, Some(state)) => {
                let mut s = Select::new(state).id(env.element_id(&node.id));
                if let Some(ph) = &p.placeholder {
                    s = s.placeholder(ph.clone());
                }
                let mut d = div().child(s);
                if p.grow {
                    d = d.flex_1().min_w_0();
                }
                d.into_any_element()
            }
            _ => unsupported("select", "only in the main layout", cx),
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
            if let Some(handler) = env.on_action(&p.action) {
                b = b.on_click(handler);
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
            let list_id: SharedString = node.id.clone().into();
            let l = list(state, move |ix, _window, cx| {
                let Some(item) = items.get(ix) else {
                    return div().into_any_element();
                };
                let mut env = item_env.clone();
                env.prefix = format!("{list_id}-{}-", item_key(item)).into();
                env.item = Some(Rc::new(item.clone()));
                env.list_item = Some((list_id.clone(), ix));
                let body = match select_template(&env.templates, item, &env.data) {
                    Some(t) => render_node(&t.layout, &env, cx),
                    None => untemplated(item, &env, cx),
                };
                div()
                    .px(px(padding))
                    .pt(px(if ix == 0 { padding } else { gap / 2. }))
                    .pb(px(gap / 2.))
                    .child(body)
                    .into_any_element()
            })
            .size_full();
            // Clipped: items scrolled out of the list must not draw over (or
            // take clicks from) the nodes around it.
            let mut d = div().relative().overflow_hidden().child(l);
            if p.grow {
                d = d.flex_1().min_h_0();
            }
            d.into_any_element()
        }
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
