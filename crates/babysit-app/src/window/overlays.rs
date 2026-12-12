//! What opens over the layout: the new-session and rename sheets
//! (`$.view.new_session`, `$.view.rename`) and the focus of shown sheets,
//! the context menu of a row, and the image preview.

use std::rc::Rc;
use std::sync::Arc;

use babysit_app_core::transport::SessionRef;
use babysit_app_core::ui::path::{self, Scope};
use gpui_kit::component::{Icon, IconName, Sizable as _};
use gpui_kit::*;
use serde_json::Value;

use super::WindowView;
use super::layout::{collect, sheet_focus, shown_sheets};
use crate::menu::{self, ContextMenuState};
use crate::style::{self, Palette};

/// An image shown in the preview sheet: the image and its size in pixels.
pub struct Preview {
    image: Arc<Image>,
    size: Option<(f32, f32)>,
}

impl WindowView {
    /// Opens the new-session sheet for `host` (`$.view.new_session`).
    pub(super) fn begin_new_session(
        &mut self,
        host: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.rename_target = None;
        self.new_session = Some(host);
        self.compose();
        // (Re)opened: its field starts again, even if it was open.
        self.shown_sheets.clear();
        self.focus_shown_sheets(window, cx);
        cx.notify();
    }

    /// Opens the rename sheet for `session`, whose title is `title`
    /// (`$.view.rename`).
    pub(super) fn begin_rename(
        &mut self,
        session: SessionRef,
        title: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.new_session = None;
        self.rename_target = Some((session, title));
        self.compose();
        self.shown_sheets.clear();
        self.focus_shown_sheets(window, cx);
        cx.notify();
    }

    /// A sheet that is shown now and was not at the last check gives its
    /// `focus` textarea (else its first) keyboard focus: its text is set to
    /// its `value` (empty without one) and selected, so typing replaces it
    /// (as renaming in Finder does).
    pub(super) fn focus_shown_sheets(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let input = self.input_values(cx);
        let scope = Scope::new(&self.data).with_input(&input);
        let mut shown = Vec::new();
        shown_sheets(&self.definition.layout, scope, &mut shown);
        for sheet in &shown {
            if self.shown_sheets.contains(&sheet.id) {
                continue;
            }
            // Its selects start again from their `default` (see
            // `sync_selects`).
            let mut selects = Vec::new();
            collect(sheet, &mut Vec::new(), &mut selects, &mut Vec::new());
            for (id, _) in selects {
                if let Some(state) = self.selects.get(&id) {
                    state.update(cx, |s, cx| s.set_selected_index(None, window, cx));
                }
            }
            let Some((id, props)) = sheet_focus(sheet) else {
                continue;
            };
            let Some(state) = self.inputs.get(&id).cloned() else {
                continue;
            };
            let value = props
                .value
                .as_deref()
                .map(|v| path::interpolate(v, scope))
                .unwrap_or_default();
            state.update(cx, |s, cx| {
                s.set_value(value, window, cx);
                s.focus(window, cx);
                s.select_all(window, cx);
            });
        }
        self.shown_sheets = shown.into_iter().map(|n| n.id.clone()).collect();
    }

    /// A sheet closed: its field (hidden now) gives up focus, which goes
    /// back to the composer on the next render.
    pub(super) fn sheet_closed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus_handle, cx);
        self.compose();
    }

    /// Opens a row's context menu at `at` (window coordinates); the window
    /// takes focus, so the arrow keys, Return and Esc go to the menu.
    pub fn open_context_menu(
        &mut self,
        at: Point<Pixels>,
        entries: Vec<babysit_app_core::ui::MenuEntry>,
        item: Option<Rc<Value>>,
        cx: &mut Context<Self>,
    ) {
        // The window takes focus on the next render (see
        // `keep_composer_focus`), so the menu's keys reach it.
        self.open_menu_at(at, gpui::Anchor::TopLeft, entries, item, cx);
    }

    /// Opens a menu with its `corner` at `at` (a button's menu on a touch
    /// screen, aligned with the button).
    pub fn open_menu_at(
        &mut self,
        at: Point<Pixels>,
        corner: gpui::Anchor,
        entries: Vec<babysit_app_core::ui::MenuEntry>,
        item: Option<Rc<Value>>,
        cx: &mut Context<Self>,
    ) {
        self.context_menu = Some(ContextMenuState {
            at,
            corner,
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
    pub(super) fn menu_key(
        &mut self,
        key: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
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
                        action: Some(a),
                        item,
                        ..
                    }) => Some((a.clone(), item.clone())),
                    _ => None,
                });
                self.close_context_menu(cx);
                if let Some((a, item)) = chosen {
                    self.run_action(&a, None, item.as_deref(), window, cx);
                }
            }
            "escape" => self.close_context_menu(cx),
            // Other keys are eaten while the menu is open.
            _ => {}
        }
        true
    }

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
    pub(super) fn render_preview(
        &self,
        p: &Preview,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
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
}
