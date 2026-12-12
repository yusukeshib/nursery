//! Editing text fields beyond GPUI Kit: readline kill and yank keys, and
//! files dropped on a textarea.

use std::ops::Range;
use std::path::PathBuf;

use babysit_app_core::ui::path::{self, Scope};
use gpui_kit::component::input::TextareaState;
use gpui_kit::*;

use super::WindowView;
use super::keys::{KillToEndOfLine, KillToStartOfLine, KillWordBackward, Yank};
use super::layout::shown_textareas;

impl WindowView {
    /// The textarea that has focus.
    pub(super) fn focused_input(&self, window: &Window, cx: &App) -> Option<Entity<TextareaState>> {
        self.inputs
            .values()
            .chain(self.item_inputs.values().map(|i| &i.state))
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

    pub(super) fn on_kill_to_end(
        &mut self,
        _: &KillToEndOfLine,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.kill(Kill::ToLineEnd, window, cx);
    }

    pub(super) fn on_kill_to_start(
        &mut self,
        _: &KillToStartOfLine,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.kill(Kill::ToLineStart, window, cx);
    }

    pub(super) fn on_kill_word(
        &mut self,
        _: &KillWordBackward,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.kill(Kill::WordBackward, window, cx);
    }

    pub(super) fn on_yank(&mut self, _: &Yank, window: &mut Window, cx: &mut Context<Self>) {
        let Some(state) = self.focused_input(window, cx) else {
            return cx.propagate();
        };
        if self.kill_buffer.is_empty() {
            return;
        }
        let text = self.kill_buffer.clone();
        state.update(cx, |s, cx| s.replace(text, window, cx));
    }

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
}

/// What ⌃K, ⌃U and ⌃W cut.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kill {
    /// To the end of the line; the line break when at the end.
    ToLineEnd,
    /// To the start of the line; the line break before when at the start.
    ToLineStart,
    /// The word before the cursor and the spaces after it (readline's
    /// `unix-word-rubout`: words are separated by whitespace).
    WordBackward,
}

/// The byte range of `text` that `kill` cuts with the cursor at `cursor`.
pub(super) fn kill_range(text: &str, cursor: usize, kill: Kill) -> Range<usize> {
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
pub(super) fn paths_text(paths: &[PathBuf]) -> String {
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
