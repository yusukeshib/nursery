//! Virtual list states: kept in line with the lists of `$` they show
//! (filled from snapshots, spliced by patches, kept in place when earlier
//! output is prepended), the collapsibles in them, and `on_reach_start`.

use std::rc::Rc;

use gpui_kit::*;
use nursery_core::engine::{Op, SessionHeader};
use nursery_core::ui::ActionProp;
use nursery_core::ui::action::{self as ui_action, Resolved};
use nursery_core::ui::path::{self, Scope};
use serde_json::Value;

use super::WindowView;
use super::actions::Then;
use super::layout::collect;

pub(super) struct ListEntry {
    pub(super) state: ListState,
    follow_tail: bool,
    /// The binding of its items (`$.current.items`).
    pub(super) items_path: String,
    pub(super) items: Rc<Vec<Value>>,
    /// Its `on_reach_start` action went to the engine, which has not
    /// answered yet.
    pub(super) reach_pending: bool,
}

impl ListEntry {
    /// The state of an empty list whose items bind to `items_path`.
    pub(super) fn new(follow_tail: bool, items_path: String) -> Self {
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
            items_path,
            items: Rc::new(Vec::new()),
            reach_pending: false,
        }
    }
}

impl WindowView {
    /// Fills every list from the data.
    pub(super) fn sync_all_lists(&mut self) {
        self.sync_lists(&[], true, 0);
    }

    /// Updates the list states after `ops` (all of them from the data when
    /// `full`). The items of the header's list ([`SessionHeader::ITEMS`])
    /// moved down by `added` (earlier output was loaded; negative when only
    /// its `earlier` row went).
    pub(super) fn sync_lists(&mut self, ops: &[Op], full: bool, added: i64) {
        let data = self.data.clone();
        let prepended_list = list_pointer(SessionHeader::ITEMS);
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
            let top = (added != 0 && pointer.is_some() && pointer == prepended_list)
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

    /// The first item of virtual list `list` was drawn: runs its
    /// `on_reach_start` action, unless the engine has not answered the one
    /// before.
    pub fn reach_start(&mut self, list: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.lists.get(list).is_none_or(|e| e.reach_pending) {
            return;
        }
        let mut lists = Vec::new();
        collect(
            &self.definition.layout,
            &mut Vec::new(),
            &mut Vec::new(),
            &mut lists,
        );
        let Some(spec) = lists
            .iter()
            .find(|l| l.0 == list)
            .and_then(|l| l.3.as_ref())
            .and_then(ActionProp::spec)
        else {
            return;
        };
        let resolved = ui_action::resolve(
            spec,
            ui_action::Context {
                scope: Scope::new(&self.data),
                header: &self.header,
                textarea: None,
            },
        );
        match resolved {
            Ok(Resolved::Nothing) => {}
            // Said once, not at every frame that draws the item.
            Err(e) if self.local_notice.as_ref() == Some(&e) => {}
            Err(e) => self.set_local_notice(e, cx),
            Ok(Resolved::Local(local)) => self.run_local(local, window, cx),
            Ok(Resolved::Engine(action)) => {
                if let Some(entry) = self.lists.get_mut(list) {
                    entry.reach_pending = true;
                }
                self.send_action(action, Then::ReachedStart(list.to_owned()), cx);
            }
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
