# Design

nursery is a Mac app for watching and steering coding agents. It follows the
macOS Human Interface Guidelines and looks like a standard Mac app (Mail,
Finder, Xcode); it does not invent its own visual language.

## Uses

Three uses carry equal weight:

1. Look over all agents on all hosts.
2. Open one and read what it does.
3. Give it instructions when needed.

## Principles

Decide details from these.

- **Content first.** The agents' activity is the content; the window chrome
  stays quiet.
- **Places have roles.** The sidebar is where to look, the content pane is
  what you look at, and the toolbar, menus and sheets are where you act.
  An action on one sidebar item sits on that item: New Session appears on
  a host when the pointer is over it; a session's actions (Rename…, Stop,
  color tags) are in its context menu.
- **Progressive disclosure.** Frequent things are always visible. Details and
  rare actions appear on demand: on hover, in a menu, in a sheet, or when a
  block is expanded.
- **Hierarchy by weight, size and position.** Color is used only when it
  means something. Normal states stay gray.
- **Familiar and consistent.** Use standard Mac patterns and controls, and do
  the same thing the same way everywhere.

## Appearance

- Follows the system appearance (light and dark) and the user's accent color.
- System semantic colors only; no custom badges or pills.
- SF Pro at macOS sizes (body 13 pt, small 11 pt) for everything written
  to be read: the user's messages, replies, thinking, dialogs, notices
  and a tool call's summary unless it is a command or pattern; SF Mono
  (12 pt) where the exact characters matter: tool names, commands,
  patterns, arguments, results, diffs, raw JSON, logs and code in replies. These are the default text size; View > Make Text
  Bigger (⌘+ or ⌘=), Make Text Smaller (⌘-) and Make Text Normal Size (⌘0)
  scale every text role of the window together, sidebar rows and text
  fields included, in steps of a body size of 10, 11, 12, 13, 14, 15, 16,
  18 and 20 pt. Push buttons keep their control size. The size is
  remembered across restarts.
- Translucent sidebar unified with the titlebar; 28 pt rows; the selection
  is a rounded accent highlight.
- Standard keys: ⌘N new session, ⌘F filter, Esc closes a sheet, a menu or the
  image preview, and otherwise, in the composer during a run, interrupts
  it (as ⌘. does), ⌥↑ in the composer takes the queued messages back, ⌘C
  copies selected text, ⌘+ / ⌘- / ⌘0 text size. ⌘N, ⌘F, ⌘., and the
  composer's Esc and ⌥↑ are bound by the default definition (see
  [ui-definition.md](ui-definition.md)); the others are the window's.

## Layout

- **Sidebar**: 260 pt wide by default; dragging its right edge resizes it
  (200 to 480 pt), and the width is remembered across restarts. One
  collapsible section per host (This Mac, then tailnet hosts). Within a
  host, agents nursery started come first, then subagents, then
  processes, each group newest first (no group headers). A row is one
  line: the kind icon (a robot for an agent, two linked nodes for a
  subagent, a terminal for a process), the session title (babysit
  `title`, e.g. a description its starter gave or the first prompt), else its
  id, and right after it the session's color tag as a small dot, as
  Finder shows tags after a file name (a long title is cut before the
  dot). Finished sessions are dimmed. A `+` appears when the pointer is over a
  host header and opens the New Session sheet for that host. A session
  row has no buttons: a click opens the session, a double click opens it
  and then the Rename sheet (as Finder renames an item), and a right click (or Control-click) on it opens its
  context menu: Rename… (the Rename sheet), Stop (while the session runs),
  a separator and Finder's row of color dots (Red,
  Orange, Yellow, Green, Blue, Purple, Gray). A session has at most one
  color: clicking a dot sets it, clicking the checked dot clears it.
  nursery keeps the colors in `state.json`; the filter also matches color
  names (`red`). Stop kills a session nursery started at once; for any
  other session (one nursery only reads) it first asks in a sheet, as a
  Mac app confirms a destructive action: “Stop “title”?” with Cancel
  (Esc) and a destructive Stop button. When a verified update of the app is ready, it
  shows as a toast floating
  at the top center of the window, over the content (nothing moves): a
  pill on a translucent material (dark in dark mode, light in light mode)
  with a leading check icon, "nursery 0.1.N is ready", an accent Restart
  to Update button and a small round ✕. It shows "Installing nursery
  0.1.N…" while it installs and the error after a failed install (with
  Restart to Update to retry), or a newer version that became ready
  meanwhile. nursery never restarts on its own. ✕ hides
  the toast for that version until a newer one is ready or nursery
  restarts; the update stays in the app menu as nursery > Restart to
  Update (0.1.N)… (Installing Update…, disabled, while it installs), which
  also retries a failed install. nursery > Check for Updates… (disabled
  while a check runs, and in builds that do not update themselves) checks
  at once; "nursery 0.1.N is up to date" or the error shows in the same
  kind of toast. At the bottom, a Filter
  field and a menu that opens upward (kinds, Running Only, hosts, Reset).
- **Header**: the session title with its color dot and one line of
  secondary text (host · kind · status; the id first when the session has
  a title). Renaming is in the session row's context menu.
- **Transcript**: the fonts above. The user's messages are on an accent-tinted band.
  Thinking is dim italic. A tool call is a one-line header (tool name,
  summary, links, status) that expands to its arguments and result on a
  click. The summary is plain text. The links a tool result carries
  (`details.links`, such as a babysit session's id) are accent text
  after the summary, separated by a quiet ` · `. They show collapsed or
  open, and a click on a link
  opens it and does not toggle the block; the rest of the header (the
  chevron, the tool name, the room beside the summary, the status) still
  toggles it. The summary is cut before the links are.
  Collapsed, a block shows what pi's terminal interface shows for pi's
  built-in tools: an `edit` its diff (always), a `write` the first 10
  lines of the content, a `bash` the last 5 lines of its output (also
  while it runs), a `find` or `ls` the first 20 lines of the result, a
  `read` only the header; any other tool shows the first 10 lines of its
  result. A `grep`, unlike in pi (the first 15 lines), shows only the
  header: its result is often that short, and a preview of all of it
  would leave nothing for collapsing to hide. Lines left out are named in quiet text,
  `... (N more lines)` below or, for `bash`, `... (N earlier lines)`
  above. So a running tool grows by a few lines at most, and the
  transcript does not jump. A call that states its purpose in a
  `description` argument, whatever the tool, shows that description as
  its summary and, collapsed, the header alone; its command, other
  arguments and result are in the body. Images in a
  result (e.g. `read` of a screenshot) show below the header even while it
  is collapsed, as in pi's TUI. Clicking an image opens a preview sheet
  with the image as large as fits the window (its aspect kept); Esc, a
  click outside the image or the close button closes it.
- **Read-only sessions look like the ones nursery controls**: a pi
  subagent (driven by its parent) has the same header (its kind reads
  `pi`), transcript, extension widgets, status line and dialog cards, each
  in the same place. Only the composer row is a note instead
  ("Read-only: this subagent is driven by its parent session."), drawn
  over the composer's row, which stays laid out but hidden, so nothing
  else moves whatever the text size; the queue has no `⌥↑` hint. A
  session nursery started has the same note once it has ended (exited,
  killed or dead): "This session has ended.", with its transcript still
  readable. A session that runs keeps its composer, disabled with the
  reason while it connects or reconnects. What differs on purpose: a
  read-only transcript is read from the end of the output (its earlier
  part loads on scrolling up), and while its last 256 KiB are replayed
  the view shows `loading history… N%` instead of a transcript scrolling
  by; a dialog's answer controls write, so a read-only session shows what
  the dialog offers and who answers instead (below).
- **Extension dialogs** sit in the transcript as pi's terminal interface
  shows them, without a card, in SF Pro (they are UI, not transcript
  text): an orange warning symbol while pi waits, the title and message,
  then the answer controls of pi's dialog: one push button per option,
  side by side and wrapping onto further lines like words (select), a
  text field with a default Submit button (input; editor, prefilled with
  the extension's text; Return submits, ⇧Return breaks the line), a
  default Confirm and a Deny button (confirm), and a Cancel push button
  on its own line below them. A click in the text field keeps the focus
  there (the composer does not take it back).
- **Extension notifications**: warnings (orange) and errors (red) are
  transcript lines; an info notification is a quiet line there that the
  next info notification replaces while nothing came after it, as pi's
  terminal interface shows its status messages (e.g. `/mcp`'s server
  list, or the sign-in URL of `/mcp login`). Once answered (or
  closed, or timed out) the controls go and a quiet line says how it
  ended. A session that cannot be answered here (read-only, or ended)
  shows the options or prefilled text instead, and how it ended; a
  read-only one adds "The session's owner answers this request." A session row
  whose session waits on a dialog has an orange dot at its end.
- **Composer**: a text field that grows with its text up to 8 lines, then
  scrolls. During a run, messages sent steer it; pi queues them, and the
  composer lists them above it as pi's terminal interface does
  (`Steering: …`, `Follow-up: …`, then `↳ ⌥↑ to edit all queued
  messages`). Interrupt (the button, Esc or ⌘.) works as pi's Esc: the
  queued messages are taken back (`clear_queue`) before the run is
  aborted, so no new turn starts with them, and they return to the
  composer, before the text it holds, separated by blank lines, the
  cursor at the end. ⌥↑ takes them back the same way without
  interrupting. Return sends; ⇧Return and ⌥Return insert a line break; pasted
  text keeps its lines. Besides the standard macOS text keys it has the
  readline (Emacs) keys pi's terminal interface has: ⌃A / ⌃E line start /
  end, ⌃B / ⌃F and ⌥B / ⌥F a character / word back / forward, ⌃D delete
  forward, ⌃H delete back, ⌃K / ⌃U cut to the end / start of the line, ⌃W
  cut the word before the cursor, ⌃Y paste the text cut last. Every text
  field of the window has these keys.
- **Status line**: one line below the composer, in secondary small text
  (11 pt) with monospaced digits so it does not jitter, as pi's terminal
  interface's footer: input, output, cache read and cache write tokens,
  the cache hit rate of the latest message, the cost, context usage /
  window (orange over 70 %, red over 90 %, pi's thresholds), then the
  extensions' statuses (sorted by key, as pi orders them) and one-line
  widgets below the editor, after a quiet `·` (left); the model with its
  thinking level (right). The line keeps its place and height while the
  composer shows, even before pi reports anything, so updates never move
  the composer. Escape sequences in extension texts are not shown; OSC 8
  hyperlinks are links (accent color) that open on a click (a
  `babysit://open` link opens its session in the window, `local` being
  the host of the session that shows it; `http` and `https` links open
  with the system; a hyperlink of any other scheme, or whose target is
  not a URL, is plain text). A read-only session has the line in the same place, from the
  latest `get_session_stats` and `get_state` answers its output holds
  (its parent asks for them). Until pi has answered (a session just
  opened, a subagent whose output holds no answer yet), the line shows
  what the transcript tells: the context the latest assistant message
  used (as a percentage of the window once `get_state` gave it, else as
  tokens, `46k context`) and its model.

## Focus, selection and drops

- **The composer has focus** whenever an open, live pi session shows it
  and no sheet or preview is open: at launch, after opening a session,
  after sending, after a sheet closes and after a click outside text
  fields and controls (the transcript, its text, empty space). The Filter field, a
  sheet's field and a dialog's text field keep focus while the user is in them. A printable key
  typed while no text field has focus goes into the composer.
- **Text is selectable** as in a document: dragging over the transcript
  (messages, replies, thinking, tool headers, arguments, results, diffs,
  notices), the header's title and subtitle or a log selects it, a double
  click selects a word, and ⌘C copies it (the composer keeps focus). A
  drag on a tool header selects its text instead of expanding the block;
  a click still toggles it, and a press on the header's text does not
  move the window. Sidebar rows and buttons stay controls: they are
  clicked, not selected from.
- **Dropped files** (from Finder) onto the session pane go into the
  composer at the cursor as their absolute paths, separated by spaces and
  single-quoted for a shell when they contain spaces or shell characters,
  as pi's terminal interface receives them. Images are inserted the same
  way. The pane is tinted with the accent color while files are dragged
  over it.

## Color

| Meaning | Color |
|---|---|
| Selection, running, links, the user's messages | Accent |
| Error, failed tool, session that ended with an error, context over 90 % | Red |
| Needs attention (pending dialog), warning, interrupted, context over 70 % | Orange |
| Tool names | Blue |
| A session's color tag (the user's choice) | That system color (red, orange, yellow, green, blue, purple, gray) |
| Edit diff | Removed lines red, added lines green |
| Everything else | Label colors (primary, secondary, tertiary) |

## UI definition vocabulary

The window is described by a JSON UI definition (see the README). It names
roles only: text styles (`title`, `body`, `secondary`, `code`, `diff`, ...),
surfaces (`card`, `band`, `accent_band`, `attention`, ...), button variants,
symbols and tints. Concrete fonts, colors and sizes live in
`crates/nursery/src/style.rs`, so every definition stays consistent with this
design.
