# UI definition

The window is described by a JSON UI definition that nursery loads at
runtime, so agents can change the layout without a rebuild. The full,
current reference is the JSON Schema printed by `nursery schema` (every node,
prop, action and the data model under `x-data-model`); this page explains how
the pieces fit.

## Files and commands

- `~/.config/nursery/ui.json` (or `--ui FILE`). While it does not exist, the
  built-in default (`crates/nursery-core/src/ui/default.json`) is used.
- The file is watched. A valid edit applies at once (text, focus and scroll
  are kept by node `id`); an invalid one keeps the last good definition. The
  load status is written to `~/.config/nursery/ui.status.json`.

```sh
nursery schema                      # JSON Schema with the data model
nursery ui default > ui.json        # the built-in definition
nursery ui check ui.json --json     # {ok, errors[], warnings[]} with JSON pointers; exit 1 on errors
nursery ui render ui.json --fixture records.jsonl [--sessions list.json] --out shot.png
nursery ui render ui.json --live [--session ts://host/ID] --out shot.png
```

`ui render` renders offscreen, without a window. With `--fixture` it replays
recorded session output through the reducer (recorded sessions and session
lists are in `crates/nursery-core/tests/fixtures/`). With `--live` it reads
the real babysit hosts with the app's saved filter, opens `--session` and
renders once every host's list and the session have loaded: what the app
would show now. It never writes to a session: every session is opened
read-only (a deck session is replayed from its output, as an exited one
is), and actions that would write to, start, stop or rename a session are
refused.

## Format

```json
{
  "version": 1,
  "layout": { "id": "root", "type": "column", "children": [ ... ] },
  "templates": [
    { "name": "user", "match": { "kind": "user" },
      "layout": { "id": "u", "type": "column", "surface": "accent_band",
                  "children": [ { "id": "t", "type": "text", "text": "{{ item.text }}" } ] } }
  ]
}
```

- **Nodes**: containers (`row`, `column`, `scroll`, `pressable`,
  `collapsible`, `sheet`, `toast`), content (`text`, `spans`, `markdown`, `icon`,
  `tag`, `raw_json`, `images`, `virtual_list`) and controls (`textarea`, `select`, `button`,
  `menu_button`). Every node needs a stable `id`; any node can have
  `visible: "<condition>"`.
- **Resizable containers**: a `row` or `column` with a fixed `width` can
  have `"resizable": {"min": 200, "max": 480}`. The user then resizes it
  by dragging its right edge (a 6 px handle inside the edge with the
  column-resize cursor; it draws nothing, so the edge looks like its
  `separator`). The width stays within `min` and `max`; `width` is the
  default and must lie within them (`ui check` reports an error
  otherwise, as for `resizable` on a `scroll`, without a `width` or inside
  a template). The app saves the width by node `id` in
  `~/.config/nursery/window.json` when a drag ends and applies it at the
  next start, clamped to the node's limits.
- **Dropping files**: a `row`, `column` or `scroll` in `layout` can have
  `"drop_files": "<textarea id>"`. Files dropped onto it (e.g. from
  Finder) are inserted into that textarea at its cursor as absolute paths,
  separated by spaces and single-quoted for a shell where needed, and the
  textarea gets focus; the container is tinted while files are dragged
  over it. Nothing is inserted while the textarea is hidden or disabled.
  `ui check` reports an id that is not a textarea of `layout`, and
  `drop_files` inside a template. The default definition drops onto its
  `main` column, into the composer.
- **The composer**: the first textarea with `autofocus` has keyboard focus
  whenever it is shown and enabled, no sheet (and no image preview) is
  open and no other textarea has focus; printable keys typed while focus
  is outside text fields go into it. Return runs its `submit`; ⇧Return and
  ⌥Return insert a line break.
- **Selectable text**: `text`, `markdown` and `raw_json` can be selected
  and copied (⌘C), except inside a `pressable`. A collapsible's header
  toggles on a click, not on a drag that selects its text.
- **Collapsed previews**: a `collapsible` with `"preview": N` shows its
  first N children after the header while it is closed, instead of the
  others (the body, shown while open). The default tool template uses it
  for pi-style previews (`item.preview_text`, `item.preview_hint_above`,
  `item.preview_hint_below`). An edit block (`item.has_diff`) starts open
  (`"open": "item.has_diff"`) so its diff shows as in pi; collapsed, it
  is the header alone. The user's toggle is kept per item key, so it
  survives new output.
- **Runs and links**: a `spans` node (`{"type": "spans", "value":
  "$.current.footer.spans", "style": "numeric"}`) draws one line from a
  list of runs `{text, url, tint, quiet}`: a run with a `url` is a link
  in the accent color that opens on a click (with the system, which
  hands `babysit://` links to the app registered for them), `tint` colors
  a run and `quiet` makes it tertiary. It keeps a line's height without
  runs. `$.current.footer` is the status line (pi's stats, then the
  extensions' statuses and one-line below-editor widgets, with OSC 8
  hyperlinks as links and other escape sequences dropped).
- **Stop confirmation**: the first `stop_session` of a session nursery
  does not control sets `$.deck.confirm_stop` (`host`, `host_label`, `id`,
  `label`, `kind`); a second one kills it, and `cancel_stop` (or any other
  action) drops it. The default definition asks in a sheet.
- **Color tags**: a `tag` node (`{"type": "tag", "value": "item.tag"}`)
  draws a session's color tag as a small dot in its system color, and
  nothing without one. A `pressable` can have a `context_menu` (a right
  click or Control-click opens it), with the entries of a `menu_button`.
  Menu entries can have a `visible` condition, and an entry
  `{"tag": "item.tag", "action": "set_tag"}` is Finder's row of color
  dots: the color set now is checked, and a click runs the action with
  the color as its `value`. `set_tag` sets a session's one color, or
  clears it when it is the current one. `ui check` reports a `tag` entry
  without an action, `set_tag` without a `value` outside such an entry,
  and unknown colors.
- **Double clicks**: a `pressable` can have a `double_action`: its first
  click runs `action` as usual, the double click runs only
  `double_action` (the default definition opens a session on a click and
  renames it on a double click). `ui check` checks it like `action`.
- **Toasts**: a `toast` (only in `layout`) is a notice floating at the
  top center of its parent, just under the title bar, over the content:
  it takes no room, so nothing moves when it appears. It is a pill on
  the toast material (translucent; dark in dark mode, light in light
  mode, with a hairline border and a shadow) with its children in a
  row, then, when it has a `dismiss` action, a small round close button
  (✕) that runs it. It shows while its `visible` holds; nursery never
  hides it on a timer. `gap` spaces the children (default 10) and
  `max_width` caps its width (default 560; long text should `truncate`).
  Put it in the root to center it in the window, after the content and
  before any sheets (later siblings draw on top). Toasts shown at once
  overlap, so show one at a time. `ui check` checks `dismiss` like a
  sheet's and reports a toast inside a template. The default definition
  shows the app update in one (`update-toast`): "nursery 0.1.N is
  ready" with Restart to Update (`apply_update`), "Installing nursery
  0.1.N…" while it installs, and the error after a failed install, with
  Restart to Update to retry; ✕ runs `dismiss_update`.
- **Images**: clicking an image of an `images` node opens it in the
  window's preview sheet (Esc, a click outside or its close button closes
  it).
- **Roles, not values**: appearance is chosen by role names (text `style`,
  `surface`, `tint`, button and textarea variants, `symbol`); see
  [design.md](design.md). There are no colors or font sizes in a definition.
- **Bindings**: paths start at `$` (the data model) or `item` (inside a
  template), then `.key` / `[index]`. Conditions are `path` or `!path`;
  strings interpolate `{{ path }}`. There is no expression language.
  `ui check` resolves every path (bindings, conditions, interpolations,
  action arguments, list sources and template `when`) against the data
  model in `x-data-model`. An `item` path resolves against the items of the
  template's `match.kind` (any kind for `*`), or the entries of a menu
  entry's `for_each` list. A path that does not resolve evaluates to `null`
  (an empty text, a false condition), so it is a warning naming the nearest
  key (`$.session.can_stopp`: did you mean `can_stop`?). So is a template
  whose `kind` no list has.
- **Templates** render `virtual_list` items: the first whose `match` fits
  (`kind`, optional `type` and `when`) wins. `type` is the record type of a
  `raw` item, the role of a `message` and the tool name of a `tool` (e.g.
  `{"kind": "tool", "type": "my_tool"}` before the generic tool
  template). Items without a template show as
  a collapsed raw-JSON row, so new pi record types stay visible.
- **Actions** (a name, or an object with `name` and arguments):
  `send_prompt`, `abort`, `dequeue`, `send_rpc`, `open_session`, `new_session`,
  `stop_session`, `cancel_stop`, `rename_session`, `set_filter`, `toggle_filter`,
  `reset_filter`, `toggle_host`, `set_tag`, `set_view`, and the window-only
  `begin_new_session` / `cancel_new_session` (the New Session sheet) and
  `begin_rename` / `cancel_rename` (the Rename sheet), `apply_update`
  (install the update in `$.deck.update` and restart; see the README's
  Updates) and `dismiss_update` (hide the update toast for that
  version: `$.deck.update.toast` turns false until a newer version is
  offered or nursery restarts; the update stays offered). A name alone works
  for actions that need no argument (`"stop_session"`); otherwise write
  `{"name": "set_view", "value": "screen"}`. The schema (`Action` and
  `ActionSpec`, and `x-actions`) lists every action, its description and
  its arguments with their types: text arguments interpolate
  `{{ path }}`; `set_filter` / `toggle_filter` take a literal `field`
  (query, hosts, kinds, running_only, namespace); `set_view`'s `value` is
  a view (transcript, log, screen) or a `{{ path }}` that gives one;
  `send_rpc`'s `rpc` is an object with a string `type`. `ui check`
  reports an unknown action as a warning (the node renders as a
  placeholder; a close name is suggested), and as errors an argument the
  action does not take (with the ones it does), a missing required
  argument, a value that is not one of the allowed ones (e.g. a filter
  field, a view, a session kind in a `kinds` value, or a tag color),
  `host` without `session`, toggling a text filter field, `set_tag`
  without a `value` outside a menu's `tag` entry, and an `input` or
  `$.input.<id>` naming no textarea or select. The window resolves the
  bindings in the arguments and sends the result to the engine (see
  [architecture.md](architecture.md)). `send_prompt`, `abort`, `send_rpc`
  and `set_view` act on the session the window shows open: the window adds
  it, and the engine refuses the action when another session is open by
  then. `send_prompt`, `abort` and `send_rpc` are refused (with a
  transcript notice) unless the session is controlled and live
  (`$.session.connected`); the composer's text stays until the prompt is
  written. `abort` interrupts as pi's Esc does (`clear_queue`, then
  `abort`) and `dequeue` only takes the queue (`clear_queue`); the texts
  taken go back to the composer (the first `autofocus` textarea), before
  its text. ⌘., and Esc in the composer with nothing to dismiss, run
  `abort` only while `$.session.can_abort`; ⌥↑ in the composer runs
  `dequeue`. A confirming
  `stop_session` less than 500 ms after the first is ignored (the second
  click of a double-click); the Stop stays pending.
- **Data model**: `$.sessions` (the sidebar: a `host` item per host, then
  its filtered `session` rows, with their color `tag`), `$.session` (the
  open session and its state, its `tag`; a deck session that no longer runs is replayed read-only:
  `$.session.connected` is false, so its composer is disabled),
  `$.current` (its transcript items, by `kind`; `$.current.stats` is
  pi's footer status line; item keys stay the same
  when earlier output is loaded, and `$.current.prepended` is how far the
  items moved), `$.log` and
  `$.screen` (process views), `$.filter`, `$.hosts`, `$.deck` (list errors,
  busy, notices, pending Stop, the open New Session and Rename sheets, and
  `update`: a verified app update with `version`, `state` (`ready`,
  `installing`, `failed`), the booleans `ready`, `installing` and
  `failed` for conditions, `toast` (not dismissed with `dismiss_update`)
  and `error`, null while there is none),
  `$.input.<id>` (controls) and `$.ui` (definition status). The window sets
  `$.input`, `$.ui`, `$.deck.new_session`, `$.deck.rename` and
  `$.deck.update`; the engine
  builds the rest. A test compares the schema with the `$` the engine builds
  from the recorded sessions (`crates/nursery-core/tests/data_model.rs`).
- **Large raw fields only when read**: a tool item's `args`, `partial` and
  `result`, an assistant item's `blocks` and a session row's `raw` are big
  copies of raw records. The engine leaves them out (they evaluate to
  `null`) unless the definition in use references them: a binding,
  condition or list source on the field, a binding that shows a whole item
  or list holding it (`{{ item }}`, `raw_json` of `$.current`), or items of
  a kind without a template (shown as raw JSON), or an `images` node on
  it. An `images` node on `item.result.content` needs only the image
  blocks: unless `result` is read otherwise, `result` is then
  `{"content": [<image blocks>]}`, and absent when there are none. The
  built-in definition reads no optional field but those images. `ui check`
  accepts such definitions; with them, the fields are there.
- An unknown node or action is a warning: it renders as a placeholder and
  the rest of the UI keeps working.
