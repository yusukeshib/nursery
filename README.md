# pi-deck

A native client (Rust + [GPUI](https://github.com/zed-industries/gpui)) for
`pi --mode rpc` sessions running under [babysit](https://github.com/yusukeshib/babysit),
locally or on any tailnet host.

The window layout is not hard-coded: it is described by a JSON **UI
definition** that pi-deck loads at runtime (a built-in default is embedded).
Agents can edit it, validate it with `pi-deck ui check`, and look at the
result with `pi-deck ui render` without opening a window.

Status: milestone M1 (vertical slice): one window per session, transcript
with streaming text, input (Enter sends `prompt`, or a steering prompt while
pi is streaming), Abort. Session list, new/stop session and richer tool
rendering come in M2/M3.

## Layout

- `crates/pi-deck-core`: no GPUI. babysit transport (`Transport` trait, CLI
  implementation), strict JSONL framing with byte-offset accounting, tolerant
  pi RPC types, session sync (open without lost or duplicated events, resume
  by offset), the pure transcript reducer, and the UI definition model,
  validation, bindings and template selection.
- `crates/pi-deck`: the GPUI app (binary `pi-deck`): definition interpreter,
  hot reload, session window, and the `schema` / `ui` commands.

## Build and run

Rust 1.100.0 is pinned in `rust-toolchain.toml` (gpui-macros 0.3.0 needs it).

```sh
# Start pi in RPC mode under babysit (here on a tailnet host):
babysit --host ts://yusuke-t4-3 run -d --no-tty --namespace pi-rpc --json -- pi --mode rpc
# => {"id":"084946d1"}

# Open it:
scripts/patch-deps.sh   # once after cloning (stages patched dependencies)
cargo run --release -p pi-deck -- --host ts://yusuke-t4-3 --session 084946d1
```

`--host` takes what babysit takes: `local` (default), an SSH destination, or
`ts://<name>`. The `babysit` binary comes from `$PATH`, or from
`PI_DECK_BABYSIT`. Closing the window does not stop the session; stop it with
`babysit --host ... kill -s ID`.

How opening works: `status` gives the current output size O, `attach --since O`
streams from there, then pi-deck sends `get_state` and `get_messages`. Lines
read before the `get_messages` response are dropped (the snapshot contains
them); everything after is applied. When the attach connection ends while
the session still runs, pi-deck attaches again from the exact byte offset it
has read.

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
pi-deck ui render ui.json --fixture records.jsonl --out shot.png [--width 900 --height 800]
```

`ui render` replays recorded session output (`babysit log --raw`, JSONL)
through the reducer and renders the definition offscreen with GPUI's headless
Metal renderer (`HeadlessAppContext`), without opening a window or needing
screen-capture permission. `crates/pi-deck-core/tests/fixtures/pi-session.jsonl`
is a real recorded session (a one-word reply, a bash tool call, a reply with
thinking).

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

- Primitives: `row`, `column`, `scroll`, `bubble` (containers with
  `children`), `text`, `markdown`, `badge`, `raw_json`, `virtual_list`,
  `textarea`, `button`. Every node needs a stable `id`; any node can have
  `visible: "<condition>"`. `pi-deck schema` lists every prop.
- Bindings: paths start at `$` (the data model: `$.session`, `$.current`
  with `items` / `streaming` / `state`, `$.input.<textarea id>`, `$.sessions`,
  `$.ui`) or `item` (inside templates), followed by `.key` / `[index]`.
  Conditions are `path` or `!path`. Strings interpolate `{{ path }}`. There is
  no expression language.
- Templates render `virtual_list` items. The first template whose `match`
  fits wins: `kind` (`user`, `assistant`, `message`, `tool`, `raw`, `text`,
  `notice`, or `*`), optional `type` (record type of `raw` items, role of
  `message` items) and optional `when` condition. Items without a template
  render as raw JSON, so new pi record types are visible without a rebuild.
- Actions: `send_prompt` (sends a textarea's text; while pi streams it is
  sent with `streamingBehavior: "steer"`), `abort`, `send_rpc` with an `rpc`
  JSON template (any pi command without a rebuild), and `open_session`,
  `new_session`, `stop_session` (reserved for M2; they show a notice).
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

## Known limitations (M1)

- One session per window, opened from the command line; no session list,
  new-session or stop yet (M2).
- Tool calls render as a simple card (name, arguments, result text);
  extension UI dialogs (`select`/`confirm`/...) show as raw records with no
  Cancel button yet, so a dialog blocks pi until its timeout (M3).
- Markdown follows Markdown rules: single newlines in assistant text are soft
  breaks.
- One GUI per session is assumed; two clients writing to the same session
  could interleave long lines.
- Attach processes are stopped when the app quits normally; if the app is
  killed, its `babysit attach` children may linger until their output pipe
  breaks.
- babysit children are spawned with an empty signal mask: Rust's
  `posix_spawn` keeps the calling thread's mask, and GPUI's background
  threads block most signals, which made `babysit status` hang waiting for its
  own `__tailnet-exec` helper. Short babysit calls also have a 15 s timeout
  and the first `status` is retried.
- macOS only is verified; the app `cargo check`s on Linux in CI but is not
  run there.
