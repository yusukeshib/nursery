# pi-deck

A native client (Rust + [GPUI](https://github.com/zed-industries/gpui)) for
`pi --mode rpc` sessions running under [babysit](https://github.com/yusukeshib/babysit),
locally or on any tailnet host.

The window layout is not hard-coded: it is described by a JSON **UI
definition** that pi-deck loads at runtime (a built-in default is embedded).
Agents can edit it, validate it with `pi-deck ui check`, and look at the
result with `pi-deck ui render` without opening a window.

Status: milestone M4 (all sessions, filters). One window: a sidebar with
every babysit session on every host, filtered (by default: running pi RPC
sessions), a New session form (host and working directory) and Stop; on the
right the open session. Sessions pi-deck started get full control: the
transcript with streaming text, input (Enter sends `prompt`, or a steering
prompt while pi is streaming) and Abort. Other pi RPC sessions (e.g.
pi-babysit subagents) show a read-only transcript; any other process shows
read-only Log and Screen views.

The transcript shows:

- assistant replies (Markdown; single newlines are kept as line breaks) and
  thinking;
- tool calls as collapsible blocks: tool name, a one-line summary of the
  arguments (command, path, ...) and the status (running, duration, error,
  interrupted) in the header; arguments and result text inside. A block is
  created as soon as the arguments start streaming, follows
  `tool_execution_start/update/end` by `toolCallId`, and is open while the
  tool runs;
- records pi-deck has no template for, unknown record types and records that
  failed to parse as collapsible raw-JSON rows (type and reason in the
  header; consecutive unknown records of one type are grouped with a count);
- non-JSON output (stderr) as dim text lines;
- connection notices (connecting, connection lost / reconnecting from an
  offset, reconnected, session exited with state and exit code, errors);
- extension dialogs (`select`, `confirm`, `input`, `editor`) with a Cancel
  button, which sends `{"type":"extension_ui_response","id":...,"cancelled":true}`
  so pi never waits on pi-deck; `notify`, `setTitle` and `set_editor_text`
  as notices.

The header shows the connection state; the composer is disabled while the
session is not connected. Pending steering and follow-up messages
(`queue_update`) are listed above the composer, extension `setStatus` texts
and `setWidget` lines next to it.

## Layout

- `crates/pi-deck-core`: no GPUI. babysit transport (`Transport` trait, CLI
  implementation, `SharedTransport` handle), strict JSONL framing with
  byte-offset accounting, tolerant pi RPC types, session sync (open without
  lost or duplicated events, resume by offset), the pure transcript reducer,
  the session list model, and the UI definition model, validation, bindings,
  action resolution and template selection.
- `crates/pi-deck`: the GPUI app (binary `pi-deck`): the deck view (session
  list polling, one session driver at a time, actions), the definition
  interpreter, hot reload, and the `schema` / `ui` commands.

## Build and run

Rust 1.100.0 is pinned in `rust-toolchain.toml` (gpui-macros 0.3.0 needs it).

```sh
# Once after cloning (stages patched dependencies):
scripts/patch-deps.sh

# Open the deck with the session list:
cargo run --release -p pi-deck

# Or open a session right away (it is also selected in the list):
cargo run --release -p pi-deck -- --host ts://yusuke-t4-3 --session 084946d1
```

`--host` takes what babysit takes: `local` (default), an SSH destination, or
`ts://<name>`. The `babysit` binary comes from `$PATH`, or from
`PI_DECK_BABYSIT`.

Sessions:

- The sidebar lists every babysit session on every host
  (`babysit list --all-hosts --json`), polled every 5 s and right after a
  start or stop. When a poll fails, the error is shown and the last list is
  kept.
- Each row has a kind, from the list row:
  - `deck`: namespace `pi-rpc` (sessions pi-deck starts): full control;
  - `pi_rpc`: any other session whose command line runs `pi` with
    `--mode rpc` as separate arguments (e.g. pi-babysit subagents, namespace
    `pi/<parent>`): read-only transcript;
  - `process`: anything else: read-only Log and Screen views.
- Filters (above the list): a text query (every word must occur in the id,
  the command line or the namespace), kinds (deck / pi rpc / process),
  running only, a host and a namespace prefix. The default is deck + pi rpc,
  running only. The filter is saved to `~/.config/pi-deck/state.json` and
  restored at the next start.
- Clicking a row opens that session. Only one session is open at a time:
  switching ends the previous connection (its `babysit attach` or `babysit
  log` process); the session itself keeps running. A session that is not in
  the list (e.g. `--session` with an unknown id) opens as a read-only
  process; `--session` waits for the first list to learn the kind.
- New session: pick a host (`local` plus `babysit hosts`), optionally a
  working directory, then Start pi. This runs
  `babysit --host H run -d --no-tty --namespace pi-rpc --json [--cwd DIR] -- pi --mode rpc`
  and opens the new session. pi keeps its normal session file.
- Stop session kills the open session with `babysit kill` (only on that
  explicit click). For any session that is not a deck session the first click
  only asks ("Click again to stop"); the second click kills it. Any other
  action in between cancels. Closing the window never stops a session.

How opening works: `status` gives the current output size O, `attach --since O`
streams from there, then pi-deck sends `get_state` and `get_messages`. Lines
read before the `get_messages` response are dropped (the snapshot contains
them); everything after is applied. When the attach connection ends while
the session still runs, pi-deck attaches again from the exact byte offset it
has read.

Read-only sessions (`pi_rpc`, `process`) are never written to: they are read
with `babysit log -s ID --raw --follow --since S`, which has no stdin pipe at
all, and their driver has no command channel. S = max(0, output_bytes -
8 MiB); when S > 0 the partial first line is dropped. There is no
`get_messages` snapshot: every line after S is applied, so a run that was
already streaming starts as a placeholder message. When the log stream ends
while the session runs, it is read again from the exact offset. For
processes, the Log view shows the last 5000 lines with escape sequences
stripped (carriage returns and backspaces applied as a terminal would), and
the Screen view shows `babysit screenshot --format json`, refreshed every
second while it is shown.

## UI definition and agent tooling

The definition lives at `~/.config/pi-deck/ui.json` (or `--ui FILE`). While
the file does not exist, the built-in default is used; `pi-deck ui default`
prints it as a starting point. The file is watched: a valid edit is applied
immediately (text inputs, focus and list scroll are kept by node `id`); an
invalid edit keeps the last good definition and shows an error badge. The
running app writes its load status to `~/.config/pi-deck/ui.status.json`:

```json
{ "status": "error", "path": ".../ui.json", "in_use": "file",
  "errors": [ { "severity": "error", "pointer": "/layout/children/0",
                "message": "missing required `id`", "expected": "a stable string id" } ],
  "warnings": [] }
```

Commands:

```sh
pi-deck schema                      # JSON Schema of the definition, with the data model (x-data-model)
pi-deck ui default > ui.json        # the built-in definition
pi-deck ui check ui.json --json     # {ok, errors[], warnings[]}; each with pointer, message, expected; exit 1 on errors
pi-deck ui render ui.json --fixture records.jsonl [--sessions list.json] --out shot.png [--width 900 --height 800]
```

`ui render` replays recorded session output (`babysit log --raw`, JSONL)
through the reducer and renders the definition offscreen with GPUI's headless
Metal renderer (`HeadlessAppContext`), without opening a window or needing
screen-capture permission. `--sessions` fills `$.sessions` from recorded
`babysit list --all-hosts --json` output. `crates/pi-deck-core/tests/fixtures/`
has real recorded sessions (system prompts stripped) and recorded session
lists (`babysit-list-all-hosts.json`: deck sessions;
`babysit-list-all-kinds.json`: deck, subagent and process rows across hosts,
with other sessions' commands replaced by neutral ones):

- `pi-session.jsonl`: a one-word reply, a shell tool call, a reply with
  thinking;
- `pi-session-tools.jsonl`: a shell tool call with output, a read of a
  missing file (tool error), a steering message sent during a tool call
  (`queue_update`), and a run aborted during a tool execution.

### Definition format

```json
{
  "version": 1,
  "layout": { "id": "root", "type": "column", "children": [ ... ] },
  "templates": [
    { "name": "user", "match": { "kind": "user" },
      "layout": { "id": "u", "type": "bubble", "side": "end",
                  "children": [ { "id": "t", "type": "text", "text": "{{ item.text }}" } ] } }
  ]
}
```

- Primitives: `row`, `column`, `scroll`, `bubble`, `pressable`,
  `collapsible` (containers with `children`), `text`, `markdown`, `badge`,
  `raw_json`, `virtual_list`, `textarea`, `select`, `button`. Every node needs
  a stable `id`; any node can have `visible: "<condition>"` (a hidden node
  takes no space). `pi-deck schema` lists every prop. Notable props:
  - containers: `gap`, `padding`, `grow`, `width`, `align`, `justify`,
    `border`, `background`;
  - `pressable`: a clickable container (e.g. a list row) with `action`,
    `selected` (a condition; highlighted while it holds) and `direction`;
  - `select`: a drop-down whose `options` is a path to an array (e.g.
    `$.hosts`), with `default` and `placeholder`; its value is
    `$.input.<id>`; `change` is an action run when the user picks a value;
  - `textarea`: `placeholder`, `submit` (action on Enter), `max_rows`,
    `grow`, `autofocus`, `disabled` (a condition; Enter does nothing while it
    holds), `value` (initial text, interpolated, e.g. `{{ $.filter.query }}`)
    and `change` (an action run after every edit, e.g. `set_filter`);
  - `collapsible`: the first child is the header (clicking it toggles), the
    other children are the body. `open` is a condition for the state before
    the user toggles it (e.g. `item.running`); toggles are kept per node and
    list item until another session is opened. `gap`, `padding`, `border`,
    `tone` (border color), `background`;
  - `markdown`: `breaks: true` renders single newlines as line breaks
    (outside code blocks), as chat replies mean them.
- Bindings: paths start at `$` (the data model) or `item` (inside templates),
  followed by `.key` / `[index]`. Conditions are `path` or `!path`. Strings
  interpolate `{{ path }}`. There is no expression language.
- Data model (`x-data-model` in `pi-deck schema`):
  - `$.session`: the open session (`open`, `running`, `host`, `id`, `status`
    = none / connecting / live / reconnecting / exited / error,
    `status_text`, flags `live` (output attached), `connected` (live and
    writable), `connecting`, `reconnecting`, `exited`, `can_abort`, and
    `offset`, `reconnect_offset`, `exit_state`, `exit_code`, `error`; `kind`,
    `writable`, `read_only`, `is_process`, `view` = transcript / log / screen
    with `view_transcript`, `view_log`, `view_screen`, and `stop_pending`,
    `stop_label` for the confirming Stop);
  - `$.current`: its transcript (`items`, `streaming`, `state` from
    `get_state`, `extension` = setStatus / setWidget / setTitle state with
    `status_text`, `widgets_above_text`, `widgets_below_text`, `queue` =
    `steering`, `follow_up`, their `*_text` and `pending`);
  - `$.input.<id>`: text of each textarea, value of each select;
  - `$.sessions`: the rows that pass the filter, newest first (`kind:
    "session"`, `key`, `session_kind` = deck / pi_rpc / process with flags
    `deck`, `pi_rpc`, `process`, `read_only`, `host`, `id`, `namespace`,
    `command` (one line), `cwd` when babysit reports one, `state`,
    `running`, `exit_code`, `started_at`, `started`, `selected`, `raw` = the
    babysit row);
  - `$.filter`: `query`, `hosts`, `kinds`, `running_only`, `namespace`,
    flags `kind_deck`, `kind_pi_rpc`, `kind_process`, `host_choice` and
    `host_choices` (for a host select: `all`, `local`, known hosts),
    `is_default`, `shown`, `total`, `hidden`;
  - `$.log`: the open process's Log view (`lines` = `{key, kind:
    "log_line", text}`, `count`, `dropped`, `truncated`);
  - `$.screen`: its Screen view (`loaded`, `text`, `cols`, `rows`, `seq`,
    `hash`, `alternate`, `error`);
  - `$.hosts`: `local`, then the hosts of `babysit hosts`;
  - `$.deck`: `list_error`, `hosts_error`, `list_loaded`, `busy` (an action
    in progress), `notice` (`level`, `error`, `text`: result of the last
    session action), `confirm_stop` (`host`, `id`, `kind` of a Stop waiting
    for its confirming click);
  - `$.ui`: definition load status.
- Templates render `virtual_list` items. The first template whose `match`
  fits wins: `kind` (`user`, `assistant`, `message`, `tool`,
  `extension_ui`, `raw`, `text`, `notice` for transcript items, `session` for
  `$.sessions` rows, `log_line` for `$.log.lines`, or `*`), optional `type` (record type of `raw` items,
  role of `message` items) and optional `when` condition. Items without a
  template render as a collapsed raw-JSON row, so new pi record types are
  visible without a rebuild. The item fields of each kind are listed under
  `ItemData` in `pi-deck schema`; for example a `tool` item has `tool_name`,
  `summary`, `status`, `status_text`, `running`, `succeeded`, `is_error`,
  `interrupted`, `args_text`, `result_text` and `duration`, and an
  `extension_ui` item has `request_id`, `method`, `title`, `message`,
  `options_text`, `pending` and `response`.
- The default definition's Cancel button on extension dialogs is a plain
  `send_rpc` with `{"type": "extension_ui_response", "id": "{{ item.request_id }}", "cancelled": true}`;
  any `extension_ui_response` sent marks its dialog as answered.
- Actions (a name, or an object with `name` and arguments):
  - `send_prompt` (`input`: textarea id): sends the textarea's text; while pi
    streams it is sent with `streamingBehavior: "steer"`;
  - `abort`;
  - `send_rpc` (`rpc`): a JSON template sent as a pi command (any pi command
    without a rebuild);
  - `open_session` (`session`, `host`): opens that session; without
    arguments, the template item's `host` / `id`;
  - `new_session` (`host`, `cwd`, both interpolated, e.g.
    `"{{ $.input.new-host }}"`): starts `pi --mode rpc` there and opens it;
  - `stop_session` (`session`, `host`): kills that session; without
    arguments the template item's, else the open one. Sessions that are not
    deck sessions need a second, confirming `stop_session`;
  - `set_filter` (`field`, `value`): sets `query`, `namespace`,
    `running_only` (true / false), `hosts` or `kinds` (comma-separated;
    `hosts` = `all` for every host); saved;
  - `toggle_filter` (`field`, `value`): flips `running_only`, or adds /
    removes `value` in `kinds` or `hosts`; saved;
  - `reset_filter`: the default filter; textareas with a `value` and selects
    with a `default` take their bound values again;
  - `set_view` (`value`): `log` or `screen` for an open process.

  `send_prompt`, `abort` and `send_rpc` are refused for read-only sessions.
  `ui check` reports arguments an action does not take, a `new_session`
  without `host`, unknown filter fields or views, and `$.input.<id>`
  references to missing inputs.
- An unknown primitive or action is a warning: that node renders as an
  "unsupported" placeholder and the rest of the UI works.

## GPUI and GPUI Kit

- `gpui` / `gpui_platform` 0.3.0 from crates.io (through GPUI Kit's facade).
- GPUI Kit (longbridge/gpui-kit) is pinned to upstream `main`
  `38686fcff7d9c1224bfe327c2cf4c4c9d9bd337f`, with one crate patched:
  upstream's `crates/component-macros/Cargo.toml` declares the dev-dependency
  `gpui = { workspace = true, default-features = false }`, which current Cargo
  rejects (`default-features = false` cannot override the workspace's
  `default-features`), so Cargo cannot load that crate from the git source.
  `patches/gpui-component-macros.patch` makes its manifest standalone;
  `scripts/patch-deps.sh` downloads the pinned revision, applies the patch
  into `patches/gpui-component-macros/` (gitignored), and the workspace
  `Cargo.toml` points `[patch."https://github.com/longbridge/gpui-kit"]` at
  it. **Run `scripts/patch-deps.sh` once after cloning and after changing the
  rev** (CI runs it). Drop the patch once upstream fixes the manifest.
- The app enables GPUI Kit's `test-support` feature: `ui render` needs its
  headless renderer.
- Optional `driver` feature: GPUI Kit's in-process driver for scripted checks
  of the real window (debug builds, `GPUI_KIT_DRIVER=stdin` or
  `socket:<path>`; see GPUI Kit's `docs/DRIVER.md`). It does not take focus
  or send global input. Example:

  ```sh
  cargo build -p pi-deck --features driver
  printf 'wait 8000\nscreenshot /tmp/shot.png\nquit\n' |
    GPUI_KIT_DRIVER=stdin ./target/debug/pi-deck --host ts://H --session ID
  ```

## Development

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

The core integration test (`crates/pi-deck-core/tests/session.rs`) runs a
fake pi RPC server (`tests/fake_pi.py`, needs `python3`) under local babysit
and covers open, sync from `get_messages`, and resume by offset after the
connection drops mid-line. Without `babysit` on `PATH` it is skipped, unless
`PI_DECK_REQUIRE_BABYSIT` is set (as in CI).

CI (GitHub Actions, ubuntu): fmt, clippy, core tests (with babysit installed),
and `cargo check` of the app with GPUI's Linux system libraries.

## Known limitations (M4)

- One open session at a time; the session list is polled (no `babysit
  events` stream yet). babysit 0.20.0 does not report a session's working
  directory, so rows show none.
- Read-only views show at most the last 8 MiB of output (a 6 MB log takes
  about 8 s to read over ts://). A pi RPC session read that way has no
  snapshot: messages from before that point are not shown, and an extension
  dialog cannot be answered (its owner answers it).
- The default definition offers one host or all hosts (a select); the filter
  itself takes any set of hosts (`set_filter hosts a,b`, `toggle_filter`).
- The Log view does not emulate cursor movement beyond carriage returns and
  backspaces; full-screen programs are better seen in the Screen view.
- Extension dialogs can only be cancelled (no real select/confirm/input/editor
  UI yet). A dialog requested before the session was opened is not shown
  (pi-deck attaches from the current output offset), so pi waits for it until
  its timeout, if any. pi-deck does not learn when pi resolves a dialog by
  timeout.
- Tool argument and result text is shown up to 200 lines per block; the
  full values stay in the item (`args`, `result`).
- Reconnecting is covered by the integration test (a cut connection), not by
  a real network loss.
- One GUI per session is assumed; two clients writing to the same session
  could interleave long lines.
- Attach processes are stopped when the app quits normally; if the app is
  killed, its `babysit attach` children may linger until their output pipe
  breaks.
- babysit children are spawned with an empty signal mask: Rust's
  `posix_spawn` keeps the calling thread's mask, and GPUI's background
  threads block most signals, which made `babysit status` hang waiting for its
  own `__tailnet-exec` helper. Short babysit calls also have a 15 s timeout
  and the first `status` is retried. Such a hang was still seen once for the
  first `list` / `hosts` calls of a run; they time out, the error shows in
  the sidebar, and the next poll recovers.
- macOS only is verified; the app `cargo check`s on Linux in CI but is not
  run there.
