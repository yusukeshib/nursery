# Architecture

## Pieces

```
            babysit (local, SSH, ts://host via babysit serve)
                 ▲  list / events / run / attach / log / kill
                 │  (Transport)
┌────────────────┴─────────────────┐
│ engine (nursery-core, no GPUI)   │  all state and behavior
└────────────────┬─────────────────┘
                 │  protocol: state, subscribe, action
              window (GPUI)
```

babysit owns session state: every host's babysit serves its own sessions
(list and changes, output, actions), and nursery connects to each host and
draws: nursery is babysit's UI. Agents observe and control sessions with the
babysit CLI directly, so nursery has no control socket or headless mode. What
is nursery's own (how sessions become transcripts and how they look) agents
check with `ui check` and `ui render`, which renders recorded data or, with
`--live`, what the app would show now on the real hosts (see
[ui-definition.md](ui-definition.md)).

- **`crates/nursery-core`**: everything that is not drawing.
  - `transport`: the `Transport` trait and its babysit CLI implementation.
    Every remote operation is a `babysit` command, so local, SSH and tailnet
    hosts work the same.
  - `engine`: owns the session list, the open session, its transcript,
    filters, notices and the actions, and builds the data model (`$`). It
    runs on its own thread with a single-threaded executor.
  - `engine::protocol`: requests (`state`, `subscribe`, `action`,
    `screenshot`), responses and events. A subscription gets a snapshot,
    then patches: `set` for a changed key, `splice` for the long lists
    (transcript items, sessions, log lines). Patches are coalesced (at most
    about 30 per second).
  - `reducer`: turns pi RPC records into transcript items; pure and tested
    against recorded sessions.
  - `ui`: the UI definition model, validation and bindings (see
    [ui-definition.md](ui-definition.md)).
- **`crates/nursery`**: the GPUI app. The window holds only view state
  (scroll, expanded blocks, focus, hover, draft text, the New Session sheet).
  It applies engine events to its copy of `$`, resolves the definition's
  bindings, and sends resolved actions. Appearance comes from `style.rs`
  (see [design.md](design.md)).

No tokio: the GPUI process uses runtime-agnostic futures (`async-process`,
`async-io`).

## Sessions

- **Kinds**, decided from the list row:
  - `deck`: namespace `pi-rpc`, started by nursery (`babysit run -d
    --namespace pi-rpc -- pi --mode rpc`). Full control.
  - `pi_rpc`: any other `pi --mode rpc`, e.g. a pi-babysit subagent.
    Read-only, because its stdin is the parent pi's RPC channel: anything
    nursery wrote would be read by pi as if the parent sent it. To instruct
    a subagent, ask its parent.
  - `process`: anything else. Read-only Log and Screen views.
- **The list** follows one `babysit events` stream per host (a snapshot, then
  changes), applied every 0.5 s; the host list is re-read every 60 s. If
  events are unavailable it falls back to polling `babysit list
  --all-hosts`. `babysit events` ends when its stdin closes, so nursery keeps
  that pipe open. Each row's `status` from babysit is shown as is (`dead`
  when the owner died without recording an exit); for older babysit it is
  derived from `state` and `alive`.
- **Opening a deck session**: `status` gives the output size O, `attach
  --since O` streams from there, then `get_state` and `get_messages` give the
  snapshot. After a disconnect it re-attaches from the exact byte offset it
  has read, so nothing is lost or duplicated.
- **Opening a read-only session**: `babysit log --raw --follow` from the
  last 256 KiB, so even multi-megabyte subagents open in about a second.
  Scrolling to the top reads the previous 256 KiB and keeps the position.
  Nothing is ever written to a read-only session.
- **Stop** runs `babysit kill` only from an explicit action. Sessions nursery
  did not start need a second, confirming Stop. Closing the window never
  stops a session.

## Decisions

- Native Mac app in Rust and GPUI rather than SwiftUI: one codebase with the
  engine, and the design goal (a standard Mac look) is reachable with GPUI
  and GPUI Kit.
- UI as a data definition that names roles: agents can change and verify the
  layout (`ui check`, `ui render`) while the design stays consistent.
- State in babysit, drawing in nursery: babysit runs on every host and is
  already what agents use, so it is the one source of truth. nursery keeps
  pi knowledge (session kinds, transcripts) so babysit stays pi-agnostic.
- An engine inside nursery separates the state built from babysit streams
  from the view, so the window holds only view state.
- `babysit events` instead of polling: polling all hosts moved about 5 MB
  every 5 s.
