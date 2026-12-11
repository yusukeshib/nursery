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
  An action on one sidebar item (New Session on a host, Stop on a session)
  sits on that item and appears on hover.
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
- SF Pro at macOS sizes (body 13 pt, small 11 pt); transcripts and code in
  SF Mono (12 pt). These are the default text size; View > Make Text
  Bigger (⌘+ or ⌘=), Make Text Smaller (⌘-) and Make Text Normal Size (⌘0)
  scale every text role of the window together, sidebar rows and text
  fields included, in steps of a body size of 10, 11, 12, 13, 14, 15, 16,
  18 and 20 pt. Push buttons keep their control size. The size is
  remembered across restarts.
- Translucent sidebar unified with the titlebar; 28 pt rows; the selection
  is a rounded accent highlight.
- Standard keys: ⌘N new session, ⌘F filter, Esc closes a sheet or the
  image preview, ⌘. aborts, ⌘C copies selected text, ⌘+ / ⌘- / ⌘0 text
  size.

## Layout

- **Sidebar**: 260 pt wide by default; dragging its right edge resizes it
  (200 to 480 pt), and the width is remembered across restarts. One
  collapsible section per host (This Mac, then tailnet hosts). Within a
  host, agents nursery started come first, then subagents, then
  processes, each group newest first (no group headers). A row is one
  line: the kind icon (a robot for an agent, two linked nodes for a
  subagent, a terminal for a process), the session title (babysit
  `title`, e.g. a pi-babysit description or the first prompt), else its
  id, and right after it the session's color tag as a small dot, as
  Finder shows tags after a file name (a long title is cut before the
  dot). Finished sessions are dimmed. A `+` appears when the pointer is over a
  host header and opens the New Session sheet for that host. When the
  pointer is over a session row, a pencil opens the Rename sheet and, for a
  running session, a stop icon appears; stopping a session nursery did not
  start needs a second click on the row's Confirm Stop. A right click (or
  Control-click) on a row opens its context menu: Rename…, Stop (when the
  session can be stopped; Confirm Stop while one waits for confirmation,
  with the same rule), a separator and Finder's row of color dots (Red,
  Orange, Yellow, Green, Blue, Purple, Gray). A session has at most one
  color: clicking a dot sets it, clicking the checked dot clears it.
  nursery keeps the colors in `state.json`; the filter also matches color
  names (`red`). When a verified update of the app is ready, a quiet
  notice sits above the Filter field: "Update available (0.1.N)" in
  secondary text and a bordered Restart to Update button. It stays until
  clicked (nursery never restarts on its own); a failed install shows why
  in red below the text. At the bottom, a Filter
  field and a menu that opens upward (kinds, Running Only, hosts, Reset).
- **Header**: the session title with its color dot and one line of
  secondary text (host · kind · status; the id first when the session has
  a title). A pencil appears when the pointer is over the title and opens
  the Rename sheet.
- **Transcript**: SF Mono. The user's messages are on an accent-tinted band.
  Thinking is dim italic. A tool call is a one-line header (tool name,
  summary, status) that expands to its arguments and result on a click; it
  stays collapsed while it runs, so the transcript does not jump. Images in a
  result (e.g. `read` of a screenshot) show below the header even while it
  is collapsed, as in pi's TUI. Clicking an image opens a preview sheet
  with the image as large as fits the window (its aspect kept); Esc, a
  click outside the image or the close button closes it. A read-only
  session shows a note where the composer would be.
- **Composer**: a text field that grows with its text up to 8 lines, then
  scrolls. Return sends; ⇧Return and ⌥Return insert a line break; pasted
  text keeps its lines. Besides the standard macOS text keys it has the
  readline (Emacs) keys pi's terminal interface has: ⌃A / ⌃E line start /
  end, ⌃B / ⌃F and ⌥B / ⌥F a character / word back / forward, ⌃D delete
  forward, ⌃H delete back, ⌃K / ⌃U cut to the end / start of the line, ⌃W
  cut the word before the cursor, ⌃Y paste the text cut last. Every text
  field of the window has these keys.
- **Status line**: below the composer, in tertiary text, pi's footer
  numbers as pi's terminal interface shows them: input, output, cache
  read and cache write tokens, the cache hit rate of the latest message,
  the cost, context usage / window (left), and the model with its
  thinking level (right). A read-only subagent shows it under its note
  only when its output holds pi's stats; otherwise it is hidden.

## Focus, selection and drops

- **The composer has focus** whenever an open, live pi session shows it
  and no sheet or preview is open: at launch, after opening a session,
  after sending, after a sheet closes and after a click outside text
  fields and controls (the transcript, its text, empty space). The Filter field and a
  sheet's field keep focus while the user is in them. A printable key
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
| Error, failed tool, session that ended with an error | Red |
| Needs attention (pending dialog), warning, interrupted | Orange |
| Tool that runs commands (bash, babysit_run) | Green |
| Tool that reads or changes files (read, edit, write, grep) | Blue |
| Tool that works with sessions or agents | Purple |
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
