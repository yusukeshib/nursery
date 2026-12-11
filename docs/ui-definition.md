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
the real babysit hosts with the app's saved filter, opens `--session`
(read-only unless it is a deck session) and renders once every host's list
and the session have loaded: what the app would show now.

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
  `collapsible`, `sheet`), content (`text`, `markdown`, `icon`, `raw_json`,
  `images`, `virtual_list`) and controls (`textarea`, `select`, `button`,
  `menu_button`). Every node needs a stable `id`; any node can have
  `visible: "<condition>"`.
- **Roles, not values**: appearance is chosen by role names (text `style`,
  `surface`, `tint`, button and textarea variants, `symbol`); see
  [design.md](design.md). There are no colors or font sizes in a definition.
- **Bindings**: paths start at `$` (the data model) or `item` (inside a
  template), then `.key` / `[index]`. Conditions are `path` or `!path`;
  strings interpolate `{{ path }}`. There is no expression language.
- **Templates** render `virtual_list` items: the first whose `match` fits
  (`kind`, optional `type` and `when`) wins. `type` is the record type of a
  `raw` item, the role of a `message` and the tool name of a `tool` (e.g.
  `{"kind": "tool", "type": "babysit_run"}` before the generic tool
  template). Items without a template show as
  a collapsed raw-JSON row, so new pi record types stay visible.
- **Actions** (a name, or an object with `name` and arguments):
  `send_prompt`, `abort`, `send_rpc`, `open_session`, `new_session`,
  `stop_session`, `rename_session`, `set_filter`, `toggle_filter`,
  `reset_filter`, `toggle_host`, `set_view`, and the window-only
  `begin_new_session` / `cancel_new_session` (the New Session sheet) and
  `begin_rename` / `cancel_rename` (the Rename sheet). The window resolves the
  bindings in their arguments and sends the result to the engine (see
  [architecture.md](architecture.md)).
- **Data model**: `$.sessions` (filtered list rows), `$.session` (the open
  session and its state), `$.current` (its transcript), `$.log` and
  `$.screen` (process views), `$.filter`, `$.hosts`, `$.deck` (list errors,
  busy, notices, pending Stop), `$.input.<id>` (controls) and `$.ui`
  (definition status).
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
