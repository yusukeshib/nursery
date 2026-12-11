//! A row's context menu (a `pressable`'s `context_menu`), drawn as a macOS
//! menu: menu material, 6 pt corners, a hairline border and a soft shadow,
//! 13 pt items 22 pt high whose highlight is a rounded accent band with
//! white text, inset separators, and Finder's row of color dots.
//!
//! gpui 0.3 has no native context menu (its platform layer builds only the
//! application and Dock menus), and GPUI Kit's popup menu has its own
//! look, so nursery draws the menu itself.

use std::rc::Rc;

use gpui_kit::component::{Icon, IconName, Sizable as _};
use gpui_kit::*;
use nursery_core::tags::TagColor;
use nursery_core::ui::path;
use nursery_core::ui::{ActionCall, ActionSpec, MenuEntry};
use serde_json::Value;

use crate::deck::DeckView;
use crate::interpret::Env;
use crate::style::{Palette, UI_FONT};

/// An open context menu.
pub struct ContextMenuState {
    /// Where it was opened (window coordinates).
    pub at: Point<Pixels>,
    pub entries: Vec<MenuEntry>,
    /// The template item of the row it belongs to.
    pub item: Option<Rc<Value>>,
    /// The highlighted row (pointer or arrow keys).
    pub highlighted: Option<usize>,
}

/// A row of the menu, its entries resolved.
#[derive(Clone)]
pub enum Row {
    Item {
        label: String,
        action: Option<ActionSpec>,
    },
    Header(String),
    Separator,
    Tags {
        set: Option<TagColor>,
        action: Option<ActionSpec>,
    },
}

impl ContextMenuState {
    /// The rows shown now: hidden entries left out, and separators only
    /// between shown rows.
    pub fn rows(&self, env: &Env) -> Vec<Row> {
        let mut env = env.clone();
        env.item = self.item.clone();
        let mut rows = Vec::new();
        let mut separator = false;
        for e in &self.entries {
            if e.visible.is_some() && !env.condition(&e.visible) {
                continue;
            }
            if e.separator {
                separator = !rows.is_empty();
                continue;
            }
            if std::mem::take(&mut separator) {
                rows.push(Row::Separator);
            }
            if let Some(h) = &e.header {
                rows.push(Row::Header(env.text(h)));
            } else if let Some(t) = &e.tag {
                let set = path::eval(t, env.scope())
                    .as_str()
                    .and_then(TagColor::parse);
                rows.push(Row::Tags {
                    set,
                    action: e.action.clone(),
                });
            } else if let Some(l) = &e.label {
                rows.push(Row::Item {
                    label: env.text(l),
                    action: e.action.clone(),
                });
            }
        }
        rows
    }
}

/// Whether row `r` can be highlighted (an item with an action).
pub fn selectable(r: &Row) -> bool {
    matches!(
        r,
        Row::Item {
            action: Some(_),
            ..
        }
    )
}

/// `a` with its `value` argument set to `value`.
pub fn with_value(a: &ActionSpec, value: &str) -> ActionSpec {
    let mut call = match a {
        ActionSpec::Name(n) => ActionCall {
            name: n.clone(),
            input: None,
            rpc: None,
            host: None,
            session: None,
            cwd: None,
            field: None,
            value: None,
        },
        ActionSpec::Full(c) => (**c).clone(),
    };
    call.value = Some(value.to_owned());
    ActionSpec::Full(Box::new(call))
}

/// Item height, inner padding and corner radii (macOS menus).
const ITEM_HEIGHT: f32 = 22.;
const PANEL_PADDING: f32 = 5.;
const ITEM_INSET: f32 = 9.;
const PANEL_RADIUS: f32 = 6.;
const HIGHLIGHT_RADIUS: f32 = 4.;
const DOT: f32 = 12.;

/// The menu over the window: a transparent layer that closes it on a click
/// outside, and the menu at its position (kept inside the window).
pub fn render(state: &ContextMenuState, env: &Env, cx: &mut Context<DeckView>) -> AnyElement {
    let p = *Palette::global(cx);
    let rows = state.rows(env);
    let item = state.item.clone();
    let mut panel = div()
        .id("context-menu")
        .flex()
        .flex_col()
        .min_w(px(180.))
        .p(px(PANEL_PADDING))
        .rounded(px(PANEL_RADIUS))
        .bg(p.menu)
        .border_1()
        .border_color(p.menu_border)
        .shadow(vec![
            BoxShadow {
                color: hsla(0., 0., 0., 0.25),
                offset: point(px(0.), px(8.)),
                blur_radius: px(24.),
                spread_radius: px(0.),
                inset: false,
            },
            BoxShadow {
                color: hsla(0., 0., 0., 0.12),
                offset: point(px(0.), px(0.)),
                blur_radius: px(1.),
                spread_radius: px(0.),
                inset: false,
            },
        ])
        .font_family(UI_FONT)
        .text_size(px(13.))
        .line_height(px(16.))
        .text_color(p.label)
        // Clicks inside do not reach the layer that closes the menu.
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation());
    for (i, row) in rows.into_iter().enumerate() {
        panel = panel.child(match row {
            Row::Separator => div()
                .h(px(11.))
                .px(px(ITEM_INSET))
                .flex()
                .items_center()
                .child(div().h(px(1.)).w_full().bg(p.menu_separator))
                .into_any_element(),
            Row::Header(text) => div()
                .h(px(ITEM_HEIGHT))
                .px(px(ITEM_INSET))
                .flex()
                .items_center()
                .text_size(px(11.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.secondary)
                .child(text)
                .into_any_element(),
            Row::Item { label, action } => {
                let on = state.highlighted == Some(i) && action.is_some();
                let mut d = div()
                    .id(SharedString::from(format!("context-menu-item-{i}")))
                    .h(px(ITEM_HEIGHT))
                    .px(px(ITEM_INSET))
                    .flex()
                    .items_center()
                    .rounded(px(HIGHLIGHT_RADIUS))
                    .child(label);
                match action {
                    None => d = d.text_color(p.tertiary),
                    Some(a) => {
                        if on {
                            d = d.bg(p.accent).text_color(p.on_accent);
                        }
                        let item = item.clone();
                        d = d
                            .on_hover(cx.listener(move |v, hovered: &bool, _, cx| {
                                v.highlight_menu_row(i, *hovered, cx)
                            }))
                            .on_click(cx.listener(move |v, _: &ClickEvent, window, cx| {
                                v.close_context_menu(cx);
                                v.run_action(&a, None, item.as_deref(), window, cx);
                            }));
                    }
                }
                d.test_support().into_any_element()
            }
            Row::Tags { set, action } => {
                let dots = TagColor::ALL.into_iter().map(|c| {
                    let checked = set == Some(c);
                    let mut dot = div()
                        .id(SharedString::from(format!("tag-{}", c.as_str())))
                        .size(px(DOT))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded_full()
                        .bg(p.tag(c))
                        .border_1()
                        .border_color(hsla(0., 0., 0., 0.12))
                        .hover(move |s| s.border_color(p.label.opacity(0.6)));
                    if checked {
                        dot = dot.child(
                            Icon::new(IconName::Check)
                                .with_size(px(9.))
                                .text_color(hsla(0., 0., 1., 1.)),
                        );
                    }
                    if let Some(a) = &action {
                        let a = with_value(a, c.as_str());
                        let item = item.clone();
                        dot = dot.on_click(cx.listener(move |v, _: &ClickEvent, window, cx| {
                            v.close_context_menu(cx);
                            v.run_action(&a, None, item.as_deref(), window, cx);
                        }));
                    }
                    dot.test_support().into_any_element()
                });
                div()
                    .h(px(ITEM_HEIGHT + 4.))
                    .px(px(ITEM_INSET))
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .children(dots.collect::<Vec<_>>())
                    .into_any_element()
            }
        });
    }
    let close = cx.listener(|v, _: &MouseDownEvent, _, cx| v.close_context_menu(cx));
    let close_right = cx.listener(|v, _: &MouseDownEvent, _, cx| v.close_context_menu(cx));
    deferred(
        div()
            .id("context-menu-layer")
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .on_mouse_down(MouseButton::Left, close)
            .on_mouse_down(MouseButton::Right, close_right)
            .child(
                anchored()
                    .position(state.at)
                    .snap_to_window_with_margin(px(4.))
                    .child(panel),
            ),
    )
    .with_priority(2)
    .into_any_element()
}

/// The next selectable row after (or before) `from`, wrapping.
pub fn step(rows: &[Row], from: Option<usize>, down: bool) -> Option<usize> {
    let n = rows.len();
    if n == 0 {
        return None;
    }
    let mut i = from.unwrap_or(if down { n - 1 } else { 0 });
    for _ in 0..n {
        i = if down { (i + 1) % n } else { (i + n - 1) % n };
        if selectable(&rows[i]) {
            return Some(i);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{ActionSpec, Row, step, with_value};

    fn item(l: &str) -> Row {
        Row::Item {
            label: l.into(),
            action: Some(ActionSpec::Name("x".into())),
        }
    }

    #[test]
    fn arrows_skip_separators_and_wrap() {
        let rows = vec![
            item("a"),
            item("b"),
            Row::Separator,
            Row::Tags {
                set: None,
                action: None,
            },
        ];
        assert_eq!(step(&rows, None, true), Some(0));
        assert_eq!(step(&rows, Some(0), true), Some(1));
        assert_eq!(step(&rows, Some(1), true), Some(0));
        assert_eq!(step(&rows, None, false), Some(1));
        assert_eq!(step(&rows, Some(0), false), Some(1));
        assert_eq!(step(&[], None, true), None);
    }

    #[test]
    fn with_value_sets_the_color() {
        let a = with_value(&ActionSpec::Name("set_tag".into()), "red");
        assert_eq!(a.call().unwrap().value.as_deref(), Some("red"));
        assert_eq!(a.name(), "set_tag");
    }
}
