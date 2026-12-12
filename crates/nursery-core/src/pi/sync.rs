//! Opening a deck session without lost or duplicated events.
//!
//! 1. `status` gives the output size O.
//! 2. Attach from O; every byte read advances the offset.
//! 3. Send `get_state` and `get_messages`. Lines read before a
//!    `get_messages` response are dropped (the snapshot already contains
//!    them); the transcript is rebuilt from its messages; every later line is
//!    applied. Until that response arrives, every attach sends the two again
//!    (the first ones may have been lost with the attachment).
//!    A watchdog guards the sync: when none of them is answered within
//!    [`SYNC_TIMEOUT`] (the input can get lost on its way to pi), they are
//!    sent again on the same attachment; when that goes unanswered too, the
//!    driver attaches again (step 6).
//! 4. The snapshot has no extension dialogs, and pi may still wait for one
//!    it asked before we synced. Meanwhile the output before O is read
//!    backwards in growing chunks (`babysit log`, read-only, alongside the
//!    attach; [`scan_before`]) until it holds [`DIALOG_SCAN_BYTES`] of lines
//!    other than command responses (one `get_messages` response holds the
//!    whole conversation, megabytes, and every client's open adds one), at
//!    most [`DIALOG_SCAN_MAX_BYTES`]. What it, the lines dropped before the
//!    snapshot and the lines after it until then say about dialogs
//!    ([`scan_dialogs`]) follows the snapshot as [`Update::Dialogs`]: a
//!    dialog asked in a run is resolved once that run settles. pi does not
//!    say when another client answered a dialog outside a run, so such a
//!    dialog shows as pending until it times out, is answered here or the
//!    session ends. (The engine also keeps the dialogs a session left
//!    pending, see [`DialogScan::restore`].)
//! 5. A `message_update` for a run already streaming creates a placeholder
//!    (see the reducer).
//! 6. When the attach ends while the session still runs, attach again from
//!    the current offset, sooner after progress and backing off while
//!    attaches end without output. When the session stopped, or the engine
//!    says it ended ([`EndSignal`]), report it. When its output is shorter
//!    than the offset (it restarted), sync again from a snapshot.
//!
//! A transcript synced before (kept by the engine when it switched away)
//! resumes instead ([`Start::resume`]): attach from the offset after its
//! last applied line, without `status` and without a snapshot, and apply
//! every line from there (its dialogs are in the transcript already). A
//! `status` running alongside checks the offset: when the output is shorter
//! (restarted) or more than [`MAX_CATCH_UP`] bytes longer, the driver syncs
//! from a snapshot at the end instead, as on a first open (steps 3 and 4).
//!
//! Commands ([`Command`]) are written only while attached; their reply says
//! whether the write succeeded. A command that arrives while not attached is
//! refused, never queued for a later attachment.
//!
//! [`SyncState`] is the pure part; [`run_session`] drives it over a
//! [`Transport`].

use std::cell::RefCell;
use std::collections::HashSet;
use std::future::Future;
use std::hash::{BuildHasher as _, Hasher as _};
use std::rc::Rc;
use std::task::Poll;
use std::time::Duration;

use anyhow::{Context as _, Result};
use futures::channel::mpsc::{TryRecvError, UnboundedReceiver, UnboundedSender};
use futures::channel::oneshot;
use futures::future::{Either, FutureExt as _, LocalBoxFuture, select};
use futures::{AsyncWriteExt, StreamExt, pin_mut};
use serde_json::Value;

use crate::framing::Framer;
use crate::pi::reducer::{DialogScan, NoticeLevel, Transcript, apply, dialog_mark, scan_dialogs};
use crate::pi::rpc::{Kind, Line, command};
use crate::tail::fetch_earlier;
use crate::transport::{SessionRef, SessionState, SessionStatus, Transport};

/// The connection to the open session, as reported by the driver.
#[derive(Debug, Clone, PartialEq)]
pub enum ConnState {
    /// Checking the session and attaching, before the snapshot arrived.
    Connecting,
    /// Attached again after a reconnect (the first sync is reported by
    /// [`Update::Reset`]).
    Live,
    /// The attachment ended while the session runs; attaching again from
    /// `offset`.
    Reconnecting { offset: u64 },
    /// The session is no longer running.
    Exited(SessionStatus),
    /// The driver gave up (status or attach failed).
    Error(String),
}

/// What the driver reports to the UI.
#[derive(Debug, Clone, PartialEq)]
pub enum Update {
    /// Rebuild the transcript from a `get_messages` snapshot. The
    /// connection is live from here on.
    Reset {
        messages: Vec<Value>,
    },
    /// Dialogs asked before the snapshot that pi may still wait for (see
    /// step 4 above; sent once, possibly empty); added unless the
    /// transcript shows them already.
    Dialogs(DialogScan),
    /// A line to apply after sync.
    Line(Line),
    /// A read-only transcript's line as read (a [`crate::framing::Frame`]'s
    /// bytes, starting at offset `start` of the output), parsed when
    /// applied; the engine keeps the bytes to rebuild the transcript when
    /// earlier output is loaded.
    Frame {
        bytes: Vec<u8>,
        start: u64,
    },
    Notice {
        level: NoticeLevel,
        text: String,
    },
    /// The connection state changed.
    State(ConnState),
    /// Stream offset after the bytes behind the preceding updates.
    Offset(u64),
    /// A read-only view started reading at byte `start` of `output_bytes`
    /// (see [`crate::tail`]). The connection is live from here on.
    Tail {
        start: u64,
        output_bytes: u64,
    },
    /// A plain-text line of a process's Log view (escapes stripped).
    LogLine(String),
    /// Attached again to resume a transcript synced before (see
    /// [`Start::resume`]): it continues with the lines from its offset. The
    /// connection is live from here on.
    Resumed,
}

impl Update {
    /// Applies an update to a transcript. A read-only transcript's line
    /// keys its items from its offset, and a [`Update::Tail`] keys what
    /// comes before the first line from the start of reading (see
    /// [`Transcript::set_source`]), so the keys stay the same when the
    /// transcript is rebuilt with earlier output.
    pub fn apply_to(&self, t: &mut Transcript) {
        match self {
            Update::Reset { messages } => t.reset_from_messages(messages),
            Update::Dialogs(scan) => t.add_open_dialogs(&scan.open),
            Update::Line(line) => apply(t, line),
            Update::Frame { bytes, start } => {
                t.set_source(line_source(*start));
                apply(t, &Line::parse(bytes));
            }
            Update::Notice { level, text } => t.push_notice(*level, text.clone()),
            Update::State(s) => match s {
                ConnState::Connecting => {}
                ConnState::Live => t.push_notice(NoticeLevel::Info, "reconnected"),
                ConnState::Reconnecting { offset } => t.push_notice(
                    NoticeLevel::Warning,
                    format!("connection lost; reconnecting from offset {offset}"),
                ),
                ConnState::Exited(s) => {
                    t.session_ended();
                    t.push_notice(NoticeLevel::Warning, format!("session {}", exit_text(s)));
                }
                ConnState::Error(e) => {
                    t.settle();
                    t.push_notice(NoticeLevel::Error, e.clone());
                }
            },
            Update::Tail { start, .. } => t.set_source(gap_source(*start)),
            // Where reading starts is shown by the view (an `earlier` row),
            // not as a transcript notice.
            Update::Offset(_) | Update::LogLine(_) | Update::Resumed => {}
        }
    }
}

/// The key source of the line starting at `offset` (see
/// [`Transcript::set_source`]).
pub fn line_source(offset: u64) -> u64 {
    offset.saturating_mul(2).saturating_add(1)
}

/// The key source of what is applied before the line starting at
/// `offset`, after the lines before it.
pub fn gap_source(offset: u64) -> u64 {
    offset.saturating_mul(2)
}

/// `exited, exit code 0`-style description of a stopped session.
pub fn exit_text(s: &SessionStatus) -> String {
    let state = match &s.state {
        SessionState::Running => "running".to_owned(),
        SessionState::Stopped(s) => s.clone(),
    };
    let code = s
        .exit_code
        .map(|c| format!(", exit code {c}"))
        .unwrap_or_default();
    format!("{state}{code}")
}

/// A pi command for the driver to write, and where to say whether it was
/// written.
#[derive(Debug)]
pub struct Command {
    pub rpc: Value,
    pub reply: Option<oneshot::Sender<Result<(), String>>>,
}

impl Command {
    /// A command and the receiver of its result.
    pub fn new(rpc: Value) -> (Self, oneshot::Receiver<Result<(), String>>) {
        let (tx, rx) = oneshot::channel();
        (
            Self {
                rpc,
                reply: Some(tx),
            },
            rx,
        )
    }

    fn answer(mut self, result: Result<(), String>) {
        if let Some(tx) = self.reply.take() {
            let _ = tx.send(result);
        }
    }
}

/// Told by the engine that the session's list row no longer runs (e.g. it
/// is `dead`: its owner died, while `babysit status` still says running).
/// The driver then stops waiting for output and reports
/// [`ConnState::Exited`] with this status. A dropped sender means nothing.
pub type EndSignal = oneshot::Receiver<SessionStatus>;

/// The status an [`EndSignal`] delivers; pending forever when its sender is
/// dropped without sending.
pub(crate) async fn ended(end: EndSignal) -> SessionStatus {
    match end.await {
        Ok(s) => s,
        Err(_) => futures::future::pending().await,
    }
}

/// A prefix for command ids that no other client uses: responses are
/// matched by id, and every client of a session sees every response.
pub(crate) fn client_prefix() -> String {
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u32(std::process::id());
    format!("nursery-{:08x}", h.finish() as u32)
}

/// Command ids and the sync phase.
#[derive(Debug, Clone)]
pub struct SyncState {
    prefix: String,
    next_id: u64,
    sent: HashSet<String>,
    /// Ids of the `get_messages` sent before the sync.
    messages_ids: HashSet<String>,
    synced: bool,
    /// Ids of the sync commands written on the current attachment while
    /// none of them has been answered (see [`SyncState::sync_answered`]).
    unanswered: HashSet<String>,
    /// One of the sync commands written on the current attachment was
    /// answered: pi reads what this attachment writes.
    answered: bool,
    /// Lines dropped before the snapshot (for diagnostics and tests).
    pub dropped: u64,
    /// Long responses to other clients skipped without parsing them (see
    /// [`SyncState::on_frame`]).
    pub skipped: u64,
    /// What of the lines read before the open dialogs were reported decides
    /// which dialogs are open ([`dialog_mark`]): those dropped before the
    /// snapshot and those after it.
    presync: Vec<Line>,
    /// The same of the output before O, once read (see step 4).
    window: Option<Vec<Line>>,
    /// pi's `isStreaming` in our first `get_state` answer: whether a run
    /// was active at the snapshot.
    streaming: bool,
    /// The open dialogs were reported.
    dialogs_done: bool,
}

impl Default for SyncState {
    fn default() -> Self {
        Self::new()
    }
}

impl SyncState {
    /// Command ids are `<prefix>-<n>` with a random per-client prefix.
    pub fn new() -> Self {
        Self::with_prefix(client_prefix())
    }

    pub fn with_prefix(prefix: impl Into<String>) -> Self {
        Self {
            prefix: prefix.into(),
            next_id: 1,
            sent: HashSet::new(),
            messages_ids: HashSet::new(),
            synced: false,
            unanswered: HashSet::new(),
            answered: false,
            dropped: 0,
            skipped: 0,
            presync: Vec::new(),
            window: None,
            streaming: false,
            dialogs_done: false,
        }
    }

    /// The output before O was read: its [`dialog_mark`]s, in order
    /// (`None`: it could not be). Returns the open dialogs when they are
    /// due now (see [`Self::open_dialogs`]).
    pub fn window_read(&mut self, marks: Option<Vec<Line>>) -> Option<Update> {
        self.window = Some(marks.unwrap_or_default());
        self.open_dialogs()
    }

    /// The dialogs asked before the snapshot that pi may still wait for
    /// (possibly none), once synced and the output before O was read: once,
    /// `None` before and after.
    pub fn open_dialogs(&mut self) -> Option<Update> {
        if !self.synced || self.dialogs_done {
            return None;
        }
        let window = self.window.take()?;
        self.dialogs_done = true;
        let presync = std::mem::take(&mut self.presync);
        Some(Update::Dialogs(scan_dialogs(
            window.iter().chain(&presync),
            self.streaming,
        )))
    }

    pub fn is_synced(&self) -> bool {
        self.synced
    }

    /// The transcript these ids belong to was synced before and continues
    /// from where it stopped: every line is applied, and its dialogs are
    /// in it already.
    pub fn resume(&mut self) {
        self.synced = true;
        self.dialogs_done = true;
        self.presync = Vec::new();
        self.window = None;
    }

    /// The stream position moved where the transcript does not continue:
    /// sync again from a `get_messages` snapshot, and find the dialogs
    /// still open from the output before the new position (step 4).
    pub fn resync(&mut self) {
        self.synced = false;
        self.presync = Vec::new();
        self.window = None;
        self.streaming = false;
        self.dialogs_done = false;
    }

    /// A new attachment: what was written on the previous one says nothing
    /// about this one.
    pub fn attached(&mut self) {
        self.unanswered.clear();
        self.answered = false;
    }

    /// A sync command written on the current attachment was answered.
    pub fn sync_answered(&self) -> bool {
        self.answered
    }

    /// Assigns an id unless the command has one, records it as ours and
    /// returns the JSONL bytes to write.
    pub fn prepare(&mut self, cmd: Value) -> Vec<u8> {
        self.prepare_with_id(cmd).1
    }

    /// [`SyncState::prepare`], and the command's id.
    fn prepare_with_id(&mut self, mut cmd: Value) -> (String, Vec<u8>) {
        let id = match cmd.get("id").and_then(Value::as_str) {
            Some(id) => id.to_owned(),
            None => {
                let id = format!("{}-{}", self.prefix, self.next_id);
                self.next_id += 1;
                if cmd.get("type").and_then(Value::as_str) != Some("extension_ui_response") {
                    cmd["id"] = Value::String(id.clone());
                }
                id
            }
        };
        if cmd.get("type").and_then(Value::as_str) == Some("get_messages") && !self.synced {
            self.messages_ids.insert(id.clone());
        }
        self.sent.insert(id.clone());
        let mut bytes = serde_json::to_vec(&cmd).expect("serializable");
        bytes.push(b'\n');
        (id, bytes)
    }

    /// Commands to send on every attach until synced (and again when the
    /// watchdog finds them unanswered).
    pub fn sync_commands(&mut self) -> Vec<Vec<u8>> {
        [
            command::get_state(),
            command::get_messages(),
            command::get_session_stats(),
        ]
        .into_iter()
        .map(|cmd| {
            let (id, bytes) = self.prepare_with_id(cmd);
            if !self.answered {
                self.unanswered.insert(id);
            }
            bytes
        })
        .collect()
    }

    /// Commands sent when a transcript resumes: the state and the session
    /// stats (the status line), which the lines since its offset may not
    /// bring. Never `get_messages`.
    pub fn resume_commands(&mut self) -> Vec<Vec<u8>> {
        vec![
            self.prepare(command::get_state()),
            self.prepare(command::get_session_stats()),
        ]
    }

    /// Commands that refresh the status line after `update` (see
    /// [`crate::pi::stats`]): the session stats after each assistant message,
    /// and the state too (model, thinking level) once a run settles. Never
    /// on a timer.
    pub fn refresh_after(&mut self, update: &Update) -> Vec<Vec<u8>> {
        let Update::Line(Line::Json(r)) = update else {
            return Vec::new();
        };
        match &r.kind {
            Kind::MessageEnd(m) if m.role == "assistant" => {
                vec![self.prepare(command::get_session_stats())]
            }
            Kind::AgentSettled { .. } => vec![
                self.prepare(command::get_state()),
                self.prepare(command::get_session_stats()),
            ],
            _ => Vec::new(),
        }
    }

    /// Classifies one framed line read from the session. A long line that
    /// starts as another client's response (a snapshot another window asked
    /// for can be megabytes) is skipped from its first keys, without parsing
    /// it.
    pub fn on_frame(&mut self, bytes: &[u8]) -> Option<Update> {
        if bytes.len() >= BIG_LINE && response_id(bytes).is_some_and(|id| !self.sent.contains(id)) {
            self.skipped += 1;
            return None;
        }
        self.on_line(Line::parse(bytes))
    }

    /// Classifies one line read from the session.
    pub fn on_line(&mut self, line: Line) -> Option<Update> {
        if let Line::Json(r) = &line
            && let Kind::Response(resp) = &r.kind
        {
            if let Some(id) = &resp.id
                && self.unanswered.contains(id)
            {
                self.answered = true;
                self.unanswered.clear();
            }
            match &resp.id {
                Some(id) if !self.sent.contains(id) => return None, // another client's
                // The first answer to any of our get_messages: the stream
                // position matches its snapshot.
                Some(id) if self.messages_ids.contains(id) && !self.synced => {
                    self.synced = true;
                    let messages = resp
                        .data
                        .as_ref()
                        .and_then(|d| d.get("messages"))
                        .and_then(Value::as_array)
                        .cloned();
                    return Some(match messages {
                        Some(messages) if resp.success => Update::Reset { messages },
                        _ => Update::Notice {
                            level: NoticeLevel::Error,
                            text: format!(
                                "get_messages failed: {}",
                                resp.error.as_deref().unwrap_or("no messages in response")
                            ),
                        },
                    });
                }
                // Our own responses (get_state) apply even before sync.
                Some(_) => {
                    if !self.synced
                        && resp.command.as_deref() == Some("get_state")
                        && let Some(s) = resp
                            .data
                            .as_ref()
                            .and_then(|d| d.get("isStreaming"))
                            .and_then(Value::as_bool)
                    {
                        self.streaming = s;
                    }
                    return Some(Update::Line(line));
                }
                None => {}
            }
        }
        // Until the open dialogs are reported, what decides them is kept.
        if !self.dialogs_done
            && let Some(mark) = dialog_mark(&line)
        {
            self.presync.push(mark);
        }
        if self.synced {
            Some(Update::Line(line))
        } else {
            self.dropped += 1;
            None
        }
    }
}

/// How much of the output before O is read for dialogs pi may still wait
/// for (step 4), not counting command responses: reading stops at the
/// first line boundary past this much of other lines. A dialog that waits
/// blocks its run, so little output follows it.
pub const DIALOG_SCAN_BYTES: u64 = 128 * 1024;

/// The most of the output before O read for dialogs, responses included.
pub const DIALOG_SCAN_MAX_BYTES: u64 = 16 * 1024 * 1024;

/// The first chunk read backwards for dialogs; each next one is twice as
/// large, up to [`DIALOG_SCAN_MAX_CHUNK`].
const DIALOG_SCAN_CHUNK: u64 = 64 * 1024;
const DIALOG_SCAN_MAX_CHUNK: u64 = 4 * 1024 * 1024;

/// The [`dialog_mark`]s of the output before `until` (step 4), in order:
/// read backwards in chunks, each [`fetch_earlier`] reading the whole lines
/// that start in it, until [`DIALOG_SCAN_BYTES`] of lines other than
/// command responses (`type: "response"`) were read, about
/// [`DIALOG_SCAN_MAX_BYTES`] in all were, or the output's start.
pub async fn scan_before<T: Transport>(
    transport: &T,
    session: &SessionRef,
    until: u64,
) -> Result<Vec<Line>> {
    // Newest first.
    let mut chunks: Vec<Vec<Line>> = Vec::new();
    let mut until = until;
    let mut counted = 0u64;
    let mut read = 0u64;
    let mut step = DIALOG_SCAN_CHUNK;
    while until > 0 && counted < DIALOG_SCAN_BYTES && read < DIALOG_SCAN_MAX_BYTES {
        let from = until.saturating_sub(step);
        let frames = fetch_earlier(transport, session, from, until).await?;
        let lengths: u64 = frames.iter().map(|f| f.bytes.len() as u64).sum();
        read += lengths.max(until - from);
        let mut marks = Vec::new();
        for f in &frames {
            // A response is told from its first keys, without parsing it.
            if response_id(&f.bytes).is_some() {
                continue;
            }
            let line = Line::parse(&f.bytes);
            if !matches!(&line, Line::Json(r) if matches!(r.kind, Kind::Response(_))) {
                counted += f.bytes.len() as u64;
            }
            marks.extend(dialog_mark(&line));
        }
        chunks.push(marks);
        // A chunk inside one long line has no line of its own: the next
        // one reads that line whole.
        until = frames.first().map_or(from, |f| f.start);
        step = (step * 2).min(DIALOG_SCAN_MAX_CHUNK);
    }
    Ok(chunks.into_iter().rev().flatten().collect())
}

/// Lines at least this long are checked for another client's response
/// before they are parsed (see [`SyncState::on_frame`]).
const BIG_LINE: usize = 64 * 1024;

/// The `id` of a line that starts as a pi response (`{"id":"...",
/// "type":"response",...`), read from the keys with plain values before
/// its first nested value (pi writes `id` and `type` first). `None` when
/// those keys do not say so, or an escape would need decoding: the line is
/// then parsed.
fn response_id(bytes: &[u8]) -> Option<&str> {
    /// How far into the line the keys are looked for.
    const HEAD: usize = 1024;
    fn ws(head: &[u8], i: &mut usize) {
        while head.get(*i).is_some_and(u8::is_ascii_whitespace) {
            *i += 1;
        }
    }
    /// A JSON string without escapes, after its opening quote.
    fn string<'a>(head: &'a [u8], i: &mut usize) -> Option<&'a [u8]> {
        let start = *i;
        loop {
            match head.get(*i)? {
                b'"' => break,
                b'\\' => return None,
                _ => *i += 1,
            }
        }
        let s = &head[start..*i];
        *i += 1;
        Some(s)
    }
    let head = &bytes[..bytes.len().min(HEAD)];
    let mut i = 0;
    let (mut id, mut response) = (None, false);
    ws(head, &mut i);
    (head.get(i) == Some(&b'{')).then_some(())?;
    i += 1;
    loop {
        ws(head, &mut i);
        (head.get(i) == Some(&b'"')).then_some(())?;
        i += 1;
        let key = string(head, &mut i)?;
        ws(head, &mut i);
        (head.get(i) == Some(&b':')).then_some(())?;
        i += 1;
        ws(head, &mut i);
        match head.get(i)? {
            b'"' => {
                i += 1;
                let value = string(head, &mut i)?;
                match key {
                    b"id" => id = Some(value),
                    b"type" => response = value == b"response",
                    _ => {}
                }
            }
            // A nested value: the keys of interest come before it.
            b'{' | b'[' => break,
            // A number, true, false or null.
            _ => {
                while !matches!(head.get(i)?, b',' | b'}') {
                    i += 1;
                }
            }
        }
        if response && id.is_some() {
            break;
        }
        ws(head, &mut i);
        match head.get(i)? {
            b',' => i += 1,
            _ => break,
        }
    }
    if !response {
        return None;
    }
    std::str::from_utf8(id?).ok()
}

/// How long the sync commands may go unanswered before they are written
/// again on the same attachment, and then before the driver attaches again.
/// (Long in unit tests, whose fake attachments never answer; the watchdog's
/// own tests set their timing.)
pub(crate) const SYNC_TIMEOUT: Duration = if cfg!(test) {
    Duration::from_secs(3600)
} else {
    APP_SYNC_TIMEOUT
};
/// [`SYNC_TIMEOUT`] in the app.
const APP_SYNC_TIMEOUT: Duration = Duration::from_millis(1500);

/// A resumed transcript catches up from its offset while at most this much
/// output came after it; with more, a snapshot is cheaper.
pub const MAX_CATCH_UP: u64 = 8 * 1024 * 1024;

/// A driver's timers: real ones, or a test's.
#[derive(Clone)]
pub(crate) struct Timing {
    sleep: Rc<dyn Fn(Duration) -> LocalBoxFuture<'static, ()>>,
    /// See [`SYNC_TIMEOUT`].
    sync_timeout: Duration,
}

impl Timing {
    fn real() -> Self {
        Self {
            sleep: Rc::new(|d| {
                async move {
                    async_io::Timer::after(d).await;
                }
                .boxed_local()
            }),
            sync_timeout: SYNC_TIMEOUT,
        }
    }

    fn sleep(&self, d: Duration) -> LocalBoxFuture<'static, ()> {
        (self.sleep)(d)
    }
}

/// How [`run_session_from`] starts.
#[derive(Debug, Clone, Default)]
pub struct Start {
    /// Command ids and the sync phase. Shared with the caller, which keeps
    /// them with its transcript to resume it later.
    pub sync: Rc<RefCell<SyncState>>,
    /// Resume a transcript synced before: every line before this offset
    /// (the start of a line) is applied to it, and none after. `None`: open
    /// from `status` and a snapshot.
    pub resume: Option<u64>,
}

/// Retries of the first `status` before giving up.
const STATUS_RETRIES: u32 = 4;

/// The first pause before attaching again, after an attach that read
/// something.
pub(crate) const RETRY_MIN: Duration = Duration::from_millis(300);
/// The longest pause between attaches that read nothing.
pub(crate) const RETRY_MAX: Duration = Duration::from_secs(10);

/// The next pause before reconnecting: short after progress, doubling (up
/// to [`RETRY_MAX`]) while connections end without output.
pub(crate) fn next_delay(previous: Duration, progressed: bool) -> Duration {
    if progressed {
        RETRY_MIN
    } else {
        (previous * 2).clamp(RETRY_MIN, RETRY_MAX)
    }
}

/// The first `status` of a session, retried a few times (reported as
/// notices).
pub(crate) async fn status_with_retries<T: Transport>(
    transport: &T,
    session: &SessionRef,
    updates: &UnboundedSender<Update>,
) -> Result<SessionStatus> {
    let mut attempt = 0u32;
    loop {
        match transport.status(session).await {
            Ok(s) => return Ok(s),
            Err(e) if attempt < STATUS_RETRIES => {
                attempt += 1;
                let _ = updates.unbounded_send(Update::Notice {
                    level: NoticeLevel::Warning,
                    text: format!("status failed (attempt {attempt}), retrying: {e:#}"),
                });
                async_io::Timer::after(Duration::from_secs(attempt as u64)).await;
            }
            Err(e) => return Err(e.context("status failed")),
        }
    }
}

/// Drives one session until `commands` closes or the session stops (or
/// `end` says it ended).
///
/// Commands from `commands` are written to the session (ids assigned by
/// [`SyncState::prepare`]); updates go to `updates`. Connection changes are
/// reported as [`Update::State`]; an error is also reported as
/// [`ConnState::Error`].
pub async fn run_session<T: Transport>(
    transport: &T,
    session: SessionRef,
    commands: UnboundedReceiver<Command>,
    end: EndSignal,
    updates: UnboundedSender<Update>,
) -> Result<()> {
    let start = Start::default();
    run_session_from(transport, session, start, commands, end, updates).await
}

/// [`run_session`], resuming a transcript synced before when `start` says
/// so.
pub async fn run_session_from<T: Transport>(
    transport: &T,
    session: SessionRef,
    start: Start,
    commands: UnboundedReceiver<Command>,
    end: EndSignal,
    updates: UnboundedSender<Update>,
) -> Result<()> {
    let timing = Timing::real();
    let result = drive(transport, session, start, commands, end, &updates, &timing).await;
    if let Err(e) = &result {
        let _ = updates.unbounded_send(Update::State(ConnState::Error(format!("{e:#}"))));
    }
    result
}

/// Refuses every command waiting in `commands`; false when it is closed.
fn refuse_waiting(commands: &mut UnboundedReceiver<Command>) -> bool {
    loop {
        match commands.try_recv() {
            Ok(c) => c.answer(Err("not connected: not sent".into())),
            Err(TryRecvError::Closed) => return false,
            Err(TryRecvError::Empty) => return true,
        }
    }
}

/// How a pause between attaches ended.
enum Pause {
    Elapsed,
    Closed,
    Ended(SessionStatus),
}

/// Waits `delay`, refusing commands meanwhile.
async fn pause(
    delay: Duration,
    timing: &Timing,
    commands: &mut UnboundedReceiver<Command>,
    end: &mut (impl Future<Output = SessionStatus> + Unpin),
) -> Pause {
    let mut timer = timing.sleep(delay);
    loop {
        let next = commands.next();
        match select(select(&mut timer, next), &mut *end).await {
            Either::Left((Either::Left(_), _)) => return Pause::Elapsed,
            Either::Left((Either::Right((Some(c), _)), _)) => {
                c.answer(Err("not connected: not sent".into()))
            }
            Either::Left((Either::Right((None, _)), _)) => return Pause::Closed,
            Either::Right((s, _)) => return Pause::Ended(s),
        }
    }
}

/// What happened while attached.
enum Event {
    Read(std::io::Result<usize>),
    Command(Option<Command>),
    Ended(SessionStatus),
    /// The sync commands went unanswered for [`SYNC_TIMEOUT`].
    Unanswered,
    /// The `status` checking a resumed transcript's offset.
    Checked(Result<SessionStatus>),
    /// The output before O was read (step 4): its dialog marks; `None`: it
    /// could not be.
    Scanned(Option<Vec<Line>>),
}

/// Reads the output before `open_at` for the dialogs pi may still wait
/// for (step 4, [`scan_before`]); `None` when it could not be read.
async fn scan_window<T: Transport>(
    transport: &T,
    session: &SessionRef,
    open_at: u64,
) -> Option<Vec<Line>> {
    match scan_before(transport, session, open_at).await {
        Ok(marks) => Some(marks),
        Err(e) => {
            eprintln!("nursery: reading the output before attaching: {e:#}");
            None
        }
    }
}

/// Writes `lines` and flushes; false when that failed.
async fn write_lines(writer: &mut crate::transport::BoxWriter, lines: &[Vec<u8>]) -> bool {
    for bytes in lines {
        if writer.write_all(bytes).await.is_err() {
            return false;
        }
    }
    writer.flush().await.is_ok()
}

/// Why a resumed transcript cannot continue from `offset` with a session
/// whose `status` is `s`, after reading up to `read`: `None` when it can.
fn resume_refused(s: &SessionStatus, offset: u64, read: u64) -> Option<String> {
    if s.output_bytes < offset {
        Some(format!(
            "the session's output ({} bytes) ends before offset {offset} (it restarted)",
            s.output_bytes
        ))
    } else if s.output_bytes.saturating_sub(read) > MAX_CATCH_UP {
        Some(format!(
            "{} bytes of output since offset {read}",
            s.output_bytes - read
        ))
    } else {
        None
    }
}

async fn drive<T: Transport>(
    transport: &T,
    session: SessionRef,
    start: Start,
    mut commands: UnboundedReceiver<Command>,
    end: EndSignal,
    updates: &UnboundedSender<Update>,
    timing: &Timing,
) -> Result<()> {
    let send = |u: Update| {
        let _ = updates.unbounded_send(u);
    };
    let end = ended(end).fuse();
    pin_mut!(end);
    let exited = |s: SessionStatus, offset: u64| {
        Update::State(ConnState::Exited(SessionStatus {
            output_bytes: offset,
            ..s
        }))
    };
    let Start { sync, resume } = start;
    let mut framer = match resume {
        // The engine shows the transcript as it was; the attach says
        // whether the session still runs.
        Some(offset) => {
            sync.borrow_mut().resume();
            Framer::new(offset)
        }
        None => {
            // The header shows the state (`connecting…`), as for a
            // read-only session; the transcript gets no notice for it.
            send(Update::State(ConnState::Connecting));
            let status = status_with_retries(transport, &session, updates).await?;
            if !status.is_running() {
                send(Update::State(ConnState::Exited(status)));
                return Ok(());
            }
            Framer::new(status.output_bytes)
        }
    };
    // Read alongside the attach (and polled only while attached) when
    // syncing from a snapshot.
    let mut scan = resume
        .is_none()
        .then(|| scan_window(transport, &session, framer.offset()).boxed_local());
    // Resuming until the first attachment is up.
    let mut resuming = resume.is_some();
    // Checks a resumed transcript's offset alongside its first attachment.
    let mut check = resume.map(|offset| (offset, transport.status(&session).boxed_local()));
    let mut reconnecting = false;
    // A write failed part way: the next attachment ends that partial line
    // first, so pi reads it as one bad line and the next command whole.
    let mut torn = false;
    let mut delay = RETRY_MIN;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        // Commands sent while not attached are refused, not queued.
        if !refuse_waiting(&mut commands) {
            return Ok(()); // the UI closed the session
        }
        let mut att = transport
            .attach(&session, framer.offset())
            .context("attach failed")?;
        let before = framer.offset();
        let syncing = !sync.borrow().is_synced();
        let mut first = Vec::new();
        if torn {
            first.push(b"\n".to_vec());
        }
        {
            let mut s = sync.borrow_mut();
            s.attached();
            if syncing {
                first.extend(s.sync_commands());
            } else if resuming {
                first.extend(s.resume_commands());
            }
        }
        let mut attached = true;
        if !first.is_empty() {
            attached = write_lines(&mut att.writer, &first).await;
            torn = !attached;
        }
        // Armed while the sync commands written here go unanswered; fires
        // once to write them again, then to attach again.
        let mut watchdog = (attached && syncing).then(|| timing.sleep(timing.sync_timeout));
        let mut resent = false;
        if attached && resuming {
            resuming = false;
            reconnecting = false;
            send(Update::Resumed);
        } else if attached && reconnecting {
            reconnecting = false;
            send(Update::State(if sync.borrow().is_synced() {
                ConnState::Live
            } else {
                ConnState::Connecting
            }));
        }
        // Where to sync again from a snapshot, and why.
        let mut resync: Option<(u64, String)> = None;
        while attached {
            // The watchdog and the check first (output that never pauses
            // must not hold them off), then output before commands: what
            // was read before the UI closed the session is applied.
            let event = futures::future::poll_fn(|cx| {
                if let Some(w) = &mut watchdog
                    && w.as_mut().poll(cx).is_ready()
                {
                    watchdog = None;
                    return Poll::Ready(Event::Unanswered);
                }
                if let Some((_, c)) = &mut check
                    && let Poll::Ready(r) = c.as_mut().poll(cx)
                {
                    return Poll::Ready(Event::Checked(r));
                }
                if let Some(s) = &mut scan
                    && let Poll::Ready(frames) = s.as_mut().poll(cx)
                {
                    scan = None;
                    return Poll::Ready(Event::Scanned(frames));
                }
                if let Poll::Ready(r) = att.reader.as_mut().poll_read(cx, &mut buf) {
                    return Poll::Ready(Event::Read(r));
                }
                if let Poll::Ready(c) = commands.poll_next_unpin(cx) {
                    return Poll::Ready(Event::Command(c));
                }
                if let Poll::Ready(s) = end.as_mut().poll(cx) {
                    return Poll::Ready(Event::Ended(s));
                }
                Poll::Pending
            })
            .await;
            match event {
                Event::Read(Ok(0)) | Event::Read(Err(_)) => attached = false,
                Event::Read(Ok(n)) => {
                    let mut refresh = Vec::new();
                    {
                        let mut s = sync.borrow_mut();
                        for frame in framer.push(&buf[..n]) {
                            if let Some(u) = s.on_frame(&frame.bytes) {
                                refresh.extend(s.refresh_after(&u));
                                let reset = matches!(u, Update::Reset { .. });
                                send(u);
                                if reset && let Some(d) = s.open_dialogs() {
                                    send(d);
                                }
                            }
                        }
                        if s.sync_answered() {
                            watchdog = None;
                        }
                    }
                    // After the last complete line: what the updates sent
                    // so far cover.
                    send(Update::Offset(framer.committed()));
                    // Best effort: a failed write ends the attachment like
                    // any other, and the next attach reads on.
                    if !refresh.is_empty() && !write_lines(&mut att.writer, &refresh).await {
                        torn = true;
                        attached = false;
                    }
                }
                Event::Unanswered if resent => {
                    send(Update::Notice {
                        level: NoticeLevel::Warning,
                        text: "sync commands unanswered again; attaching again".into(),
                    });
                    attached = false;
                }
                Event::Unanswered => {
                    resent = true;
                    send(Update::Notice {
                        level: NoticeLevel::Warning,
                        text: format!(
                            "sync commands unanswered after {:.1} s; sending them again",
                            timing.sync_timeout.as_secs_f64()
                        ),
                    });
                    let again = sync.borrow_mut().sync_commands();
                    if write_lines(&mut att.writer, &again).await {
                        watchdog = Some(timing.sleep(timing.sync_timeout));
                    } else {
                        torn = true;
                        attached = false;
                    }
                }
                Event::Scanned(marks) => {
                    if let Some(u) = sync.borrow_mut().window_read(marks) {
                        send(u);
                    }
                }
                Event::Checked(r) => {
                    let (offset, _) = check.take().expect("checking");
                    // A session that stopped ends the attachment; a failed
                    // check leaves the transcript as it is.
                    if let Ok(s) = r
                        && s.is_running()
                        && let Some(why) = resume_refused(&s, offset, framer.offset())
                    {
                        resync = Some((s.output_bytes, why));
                        attached = false;
                    }
                }
                Event::Command(Some(cmd)) => {
                    let bytes = sync.borrow_mut().prepare(cmd.rpc.clone());
                    if write_lines(&mut att.writer, &[bytes]).await {
                        cmd.answer(Ok(()));
                    } else {
                        // The attachment broke: attach again.
                        cmd.answer(Err("connection lost: not sent".into()));
                        torn = true;
                        attached = false;
                    }
                }
                Event::Command(None) => return Ok(()), // the UI closed the session
                Event::Ended(s) => {
                    send(exited(s, framer.offset()));
                    return Ok(());
                }
            }
        }
        drop(att);
        // A check still waiting is answered by the status below.
        let checking = check.take().is_some();
        if resync.is_none() {
            delay = next_delay(delay, framer.offset() > before);
            let status = transport.status(&session).await;
            if let Ok(s) = &status {
                if !s.is_running() {
                    send(Update::State(ConnState::Exited(s.clone())));
                    return Ok(());
                }
                // Every byte read is in the output, unless it restarted.
                let read = framer.offset();
                resync = resume_refused(s, read, read)
                    .filter(|_| checking || s.output_bytes < read)
                    .map(|why| (s.output_bytes, why));
            }
            if resync.is_none() {
                if !reconnecting {
                    reconnecting = true;
                    send(Update::State(ConnState::Reconnecting {
                        offset: framer.offset(),
                    }));
                }
                let wait = match status {
                    Ok(_) => delay,
                    Err(e) => {
                        send(Update::Notice {
                            level: NoticeLevel::Warning,
                            text: format!("status failed, retrying: {e:#}"),
                        });
                        delay.max(Duration::from_secs(2))
                    }
                };
                match pause(wait, timing, &mut commands, &mut end).await {
                    Pause::Elapsed => {}
                    Pause::Closed => return Ok(()),
                    Pause::Ended(s) => {
                        send(exited(s, framer.offset()));
                        return Ok(());
                    }
                }
            }
        }
        // Sync again from a snapshot at the end of the output, as a first
        // open does; the transcript shows what it had until then.
        if let Some((at, why)) = resync {
            sync.borrow_mut().resync();
            framer = Framer::new(at);
            scan = Some(scan_window(transport, &session, at).boxed_local());
            resuming = false;
            reconnecting = false;
            send(Update::State(ConnState::Connecting));
            send(Update::Notice {
                level: NoticeLevel::Info,
                text: format!("{why}: loading the transcript again"),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn line(v: Value) -> Line {
        Line::parse(v.to_string().as_bytes())
    }

    #[test]
    fn drops_lines_before_snapshot_and_applies_after() {
        let mut s = SyncState::with_prefix("c");
        let cmds = s.sync_commands();
        let state: Value = serde_json::from_slice(&cmds[0]).unwrap();
        let msgs: Value = serde_json::from_slice(&cmds[1]).unwrap();
        assert_eq!(state["id"], "c-1");
        assert_eq!(msgs["id"], "c-2");

        assert_eq!(s.on_line(line(json!({"type":"agent_start"}))), None);
        assert!(matches!(
            s.on_line(line(
                json!({"id":"c-1","type":"response","command":"get_state","success":true,"data":{}})
            )),
            Some(Update::Line(_))
        ));
        assert_eq!(
            s.on_line(line(
                json!({"id":"other-9","type":"response","command":"prompt","success":true})
            )),
            None
        );
        let u = s.on_line(line(json!({"id":"c-2","type":"response","command":"get_messages","success":true,"data":{"messages":[{"role":"user","content":"x"}]}})));
        assert!(matches!(u, Some(Update::Reset { messages }) if messages.len() == 1));
        assert!(s.is_synced());
        assert!(matches!(
            s.on_line(line(json!({"type":"agent_end"}))),
            Some(Update::Line(_))
        ));
        assert_eq!(s.dropped, 1);
    }

    #[test]
    fn resent_sync_commands_sync_on_the_first_answer() {
        let mut s = SyncState::with_prefix("c");
        s.sync_commands();
        // The attach broke; the next one sends them again with new ids.
        let again = s.sync_commands();
        let msgs: Value = serde_json::from_slice(&again[1]).unwrap();
        assert_eq!(msgs["id"], "c-5");
        // Whichever answer comes first syncs; the other is then a plain line.
        let answer = |id: &str| {
            line(
                json!({"id": id, "type": "response", "command": "get_messages",
                "success": true, "data": {"messages": []}}),
            )
        };
        assert!(matches!(
            s.on_line(answer("c-2")),
            Some(Update::Reset { .. })
        ));
        assert!(matches!(s.on_line(answer("c-5")), Some(Update::Line(_))));
    }

    #[test]
    fn stats_are_asked_for_after_assistant_messages_and_runs() {
        let mut s = SyncState::with_prefix("c");
        let types = |cmds: Vec<Vec<u8>>| -> Vec<String> {
            cmds.iter()
                .map(|b| {
                    serde_json::from_slice::<Value>(b).unwrap()["type"]
                        .as_str()
                        .unwrap()
                        .to_owned()
                })
                .collect()
        };
        assert_eq!(
            types(s.sync_commands()),
            ["get_state", "get_messages", "get_session_stats"]
        );
        let up = |v: Value| Update::Line(line(v));
        let assistant =
            up(json!({"type": "message_end", "message": {"role": "assistant", "content": []}}));
        assert_eq!(types(s.refresh_after(&assistant)), ["get_session_stats"]);
        let user = up(json!({"type": "message_end", "message": {"role": "user", "content": "x"}}));
        assert!(s.refresh_after(&user).is_empty());
        let settled = up(json!({"type": "agent_settled"}));
        assert_eq!(
            types(s.refresh_after(&settled)),
            ["get_state", "get_session_stats"]
        );
        assert!(s.refresh_after(&up(json!({"type": "turn_end"}))).is_empty());
    }

    #[test]
    fn command_ids_differ_per_client() {
        let a = SyncState::new();
        let b = SyncState::new();
        assert_ne!(a.prefix, b.prefix);
        assert!(a.prefix.starts_with("nursery-"));
    }

    /// The dialogs of the output before O, of the lines dropped before the
    /// snapshot and of those after it until then follow the snapshot once
    /// both are known. A run settling closes only the dialogs asked inside
    /// it (after its `agent_start`, or before it when it was the first
    /// boundary); an extension command's dialog stays open.
    #[test]
    fn dialogs_before_the_snapshot_follow_it() {
        let request = |id: &str| json!({"type": "extension_ui_request", "id": id, "method": "confirm", "title": "?"});
        let settled = json!({"type": "agent_settled", "aborted": false});
        let start = json!({"type": "agent_start"});
        let marks = |records: &[Value]| {
            records
                .iter()
                .filter_map(|r| dialog_mark(&line(r.clone())))
                .collect::<Vec<_>>()
        };
        let snapshot = json!({"id": "c-2", "type": "response", "command": "get_messages",
            "success": true, "data": {"messages": []}});
        let scan = |u: Option<Update>| match u {
            Some(Update::Dialogs(scan)) => scan,
            other => panic!("not dialogs: {other:?}"),
        };
        let ids = |u: Option<Update>| {
            scan(u)
                .open
                .iter()
                .map(|d| d.id().to_owned())
                .collect::<Vec<_>>()
        };

        // The snapshot first, then the output before O.
        let mut s = SyncState::with_prefix("c");
        s.sync_commands();
        // Dropped before the snapshot (and fire-and-forget requests are
        // not dialogs).
        assert_eq!(s.on_line(line(request("late"))), None);
        assert_eq!(
            s.on_line(line(json!({"type": "extension_ui_request", "id": "n",
                "method": "notify", "message": "hi"}))),
            None
        );
        assert!(matches!(
            s.on_line(line(snapshot.clone())),
            Some(Update::Reset { .. })
        ));
        assert_eq!(
            s.open_dialogs(),
            None,
            "the output before O is not read yet"
        );
        // `old` was asked in the run that settles (the first boundary is
        // its settling).
        let window = marks(&[request("old"), settled.clone(), request("open")]);
        let found = scan(s.window_read(Some(window)));
        let open: Vec<&str> = found.open.iter().map(|d| d.id()).collect();
        assert_eq!(open, ["open", "late"]);
        assert!(found.settled);
        assert_eq!(found.asked.len(), 3);
        assert_eq!(s.open_dialogs(), None, "once");

        // The output before O first; a run settles after the snapshot.
        let mut s = SyncState::with_prefix("c");
        s.sync_commands();
        assert_eq!(s.window_read(Some(marks(&[request("open")]))), None);
        assert!(matches!(
            s.on_line(line(snapshot.clone())),
            Some(Update::Reset { .. })
        ));
        assert_eq!(ids(s.open_dialogs()), ["open"]);
        let mut s = SyncState::with_prefix("c");
        s.sync_commands();
        s.on_line(line(snapshot.clone()));
        s.on_line(line(settled.clone()));
        assert!(ids(s.window_read(Some(marks(&[request("open")])))).is_empty());

        // An extension command's dialog (asked between runs) outlives the
        // runs settling after it; one asked in a run does not.
        let mut s = SyncState::with_prefix("c");
        s.sync_commands();
        s.on_line(line(snapshot.clone()));
        s.on_line(line(start.clone()));
        s.on_line(line(request("in-run")));
        s.on_line(line(settled.clone()));
        let window = marks(&[start.clone(), settled.clone(), request("command")]);
        assert_eq!(ids(s.window_read(Some(window))), ["command"]);

        // No run boundary at all: pi's `isStreaming` at the snapshot says
        // whether they were asked in a run.
        for streaming in [false, true] {
            let mut s = SyncState::with_prefix("c");
            s.sync_commands();
            s.on_line(line(json!({"id": "c-1", "type": "response",
                "command": "get_state", "success": true,
                "data": {"isStreaming": streaming}})));
            s.on_line(line(snapshot.clone()));
            let found = scan(s.window_read(Some(marks(&[request("d")]))));
            assert_eq!(found.open[0].in_run, streaming);
        }

        // Reading failed: only what was dropped before the snapshot.
        let mut s = SyncState::with_prefix("c");
        s.sync_commands();
        s.on_line(line(request("late")));
        s.on_line(line(snapshot));
        assert_eq!(ids(s.window_read(None)), ["late"]);
    }

    #[test]
    fn extension_ui_response_keeps_request_id() {
        let mut s = SyncState::new();
        let b = s.prepare(command::extension_ui_cancel("uuid-1"));
        let v: Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(v["id"], "uuid-1");
        assert_eq!(*b.last().unwrap(), b'\n');
    }

    #[test]
    fn reconnect_delay_backs_off_without_progress() {
        let mut d = RETRY_MIN;
        let mut seen = Vec::new();
        for _ in 0..8 {
            d = next_delay(d, false);
            seen.push(d);
        }
        assert_eq!(seen[0], RETRY_MIN * 2);
        assert!(seen.windows(2).all(|w| w[1] >= w[0]));
        assert_eq!(*seen.last().unwrap(), RETRY_MAX);
        assert_eq!(next_delay(RETRY_MAX, true), RETRY_MIN);
    }

    // -- The driver, on a fake transport and a fake clock -----------------

    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use futures::executor::LocalPool;
    use futures::task::LocalSpawnExt as _;
    use futures::{AsyncWrite, TryStreamExt as _};

    use crate::transport::{
        Attachment, LogStream, RunSpec, SessionInfo, SessionState, SessionStatus,
    };

    /// One attachment of [`Pipe`].
    struct Attached {
        since: u64,
        /// Commands written to it.
        writes: Arc<Mutex<Vec<Value>>>,
        /// Its output (dropped: the attachment ends).
        out: Option<futures::channel::mpsc::UnboundedSender<Vec<u8>>>,
        /// Not dropped by the driver yet.
        open: Arc<AtomicBool>,
    }

    /// A session whose attachments output what a test sends them. Its
    /// output cannot be read with `log` (counted).
    #[derive(Clone, Default)]
    struct Pipe {
        attaches: Arc<Mutex<Vec<Attached>>>,
        logs: Arc<AtomicUsize>,
        statuses: Arc<AtomicUsize>,
        output_bytes: Arc<AtomicU64>,
    }

    struct Writes {
        writes: Arc<Mutex<Vec<Value>>>,
        buf: Vec<u8>,
    }

    impl AsyncWrite for Writes {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            data: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            self.buf.extend_from_slice(data);
            while let Some(p) = self.buf.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = self.buf.drain(..=p).collect();
                let v = serde_json::from_slice(&line).unwrap();
                self.writes.lock().unwrap().push(v);
            }
            Poll::Ready(Ok(data.len()))
        }
        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_close(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    struct Closes(Arc<AtomicBool>);

    impl Drop for Closes {
        fn drop(&mut self) {
            self.0.store(false, Ordering::SeqCst);
        }
    }

    impl Transport for Pipe {
        async fn status(&self, _: &SessionRef) -> Result<SessionStatus> {
            self.statuses.fetch_add(1, Ordering::SeqCst);
            Ok(SessionStatus {
                state: SessionState::Running,
                output_bytes: self.output_bytes.load(Ordering::SeqCst),
                exit_code: None,
            })
        }
        fn attach(&self, _: &SessionRef, since: u64) -> Result<Attachment> {
            let (tx, rx) = futures::channel::mpsc::unbounded::<Vec<u8>>();
            let writes = Arc::new(Mutex::new(Vec::new()));
            let open = Arc::new(AtomicBool::new(true));
            self.attaches.lock().unwrap().push(Attached {
                since,
                writes: writes.clone(),
                out: Some(tx),
                open: open.clone(),
            });
            Ok(Attachment {
                reader: Box::pin(rx.map(Ok::<_, std::io::Error>).into_async_read()),
                writer: Box::pin(Writes {
                    writes,
                    buf: Vec::new(),
                }),
                guard: Box::new(Closes(open)),
            })
        }
        fn log(&self, _: &SessionRef, _: u64, _: bool) -> Result<LogStream> {
            self.logs.fetch_add(1, Ordering::SeqCst);
            anyhow::bail!("no log")
        }
        async fn screenshot(&self, _: &SessionRef) -> Result<crate::screen::Screen> {
            anyhow::bail!("no screen")
        }
        async fn list(&self, _: &str) -> Result<Vec<SessionInfo>> {
            Ok(Vec::new())
        }
        async fn hosts(&self) -> Result<Vec<String>> {
            Ok(Vec::new())
        }
        async fn run(&self, _: &RunSpec) -> Result<SessionRef> {
            anyhow::bail!("no run")
        }
        async fn kill(&self, _: &SessionRef) -> Result<()> {
            Ok(())
        }
    }

    /// Timers that fire when the test advances the time.
    #[derive(Clone, Default)]
    struct Clock(Rc<RefCell<ClockState>>);

    #[derive(Default)]
    struct ClockState {
        now: Duration,
        timers: Vec<(Duration, oneshot::Sender<()>)>,
    }

    impl Clock {
        fn timing(&self) -> Timing {
            let clock = self.clone();
            Timing {
                sleep: Rc::new(move |d| {
                    let (tx, rx) = oneshot::channel();
                    let mut s = clock.0.borrow_mut();
                    let at = s.now + d;
                    s.timers.push((at, tx));
                    async move {
                        let _ = rx.await;
                    }
                    .boxed_local()
                }),
                sync_timeout: APP_SYNC_TIMEOUT,
            }
        }

        fn advance(&self, d: Duration) {
            let due: Vec<_> = {
                let mut s = self.0.borrow_mut();
                s.now += d;
                let now = s.now;
                let (due, rest) = std::mem::take(&mut s.timers)
                    .into_iter()
                    .partition(|(at, _)| *at <= now);
                s.timers = rest;
                due
            };
            for (_, tx) in due {
                let _ = tx.send(());
            }
        }
    }

    /// A driver on a [`Pipe`] and a [`Clock`].
    struct Harness {
        pool: LocalPool,
        pipe: Pipe,
        clock: Clock,
        _commands: UnboundedSender<Command>,
        updates: UnboundedReceiver<Update>,
        _end: oneshot::Sender<SessionStatus>,
        seen: Vec<Update>,
    }

    impl Harness {
        /// Starts a driver on a session with `output_bytes` of output.
        fn start(output_bytes: u64, start: Start) -> Self {
            let pool = LocalPool::new();
            let pipe = Pipe::default();
            pipe.output_bytes.store(output_bytes, Ordering::SeqCst);
            let clock = Clock::default();
            let (cmd_tx, cmd_rx) = futures::channel::mpsc::unbounded();
            let (up_tx, up_rx) = futures::channel::mpsc::unbounded();
            let (end_tx, end_rx) = oneshot::channel();
            let (p, timing) = (pipe.clone(), clock.timing());
            pool.spawner()
                .spawn_local(async move {
                    let session = SessionRef::new("local", "s");
                    drive(&p, session, start, cmd_rx, end_rx, &up_tx, &timing)
                        .await
                        .unwrap();
                })
                .unwrap();
            let mut h = Self {
                pool,
                pipe,
                clock,
                _commands: cmd_tx,
                updates: up_rx,
                _end: end_tx,
                seen: Vec::new(),
            };
            h.run();
            h
        }

        fn run(&mut self) {
            self.pool.run_until_stalled();
            while let Ok(u) = self.updates.try_recv() {
                self.seen.push(u);
            }
        }

        fn advance(&mut self, d: Duration) {
            self.clock.advance(d);
            self.run();
        }

        fn attaches(&self) -> usize {
            self.pipe.attaches.lock().unwrap().len()
        }

        fn since(&self, i: usize) -> u64 {
            self.pipe.attaches.lock().unwrap()[i].since
        }

        fn is_open(&self, i: usize) -> bool {
            self.pipe.attaches.lock().unwrap()[i]
                .open
                .load(Ordering::SeqCst)
        }

        fn writes(&self, i: usize) -> Vec<Value> {
            self.pipe.attaches.lock().unwrap()[i]
                .writes
                .lock()
                .unwrap()
                .clone()
        }

        fn types(&self, i: usize) -> Vec<String> {
            self.writes(i)
                .iter()
                .map(|v| v["type"].as_str().unwrap().to_owned())
                .collect()
        }

        /// The id of the last `ty` command written to attachment `i`.
        fn id_of(&self, i: usize, ty: &str) -> String {
            let w = self.writes(i);
            let cmd = w.iter().rev().find(|v| v["type"] == ty).unwrap();
            cmd["id"].as_str().unwrap().to_owned()
        }

        /// Attachment `i` outputs `line`.
        fn output(&mut self, i: usize, line: Value) {
            let mut bytes = line.to_string().into_bytes();
            bytes.push(b'\n');
            let attaches = self.pipe.attaches.lock().unwrap();
            attaches[i]
                .out
                .as_ref()
                .unwrap()
                .unbounded_send(bytes)
                .unwrap();
            drop(attaches);
            self.run();
        }

        fn notices(&self) -> Vec<String> {
            self.seen
                .iter()
                .filter_map(|u| match u {
                    Update::Notice { text, .. } => Some(text.clone()),
                    _ => None,
                })
                .collect()
        }
    }

    const SYNC: [&str; 3] = ["get_state", "get_messages", "get_session_stats"];

    fn response(id: &str, command: &str, data: Value) -> Value {
        json!({"id": id, "type": "response", "command": command, "success": true, "data": data})
    }

    #[test]
    fn unanswered_sync_commands_are_sent_again_then_the_driver_attaches_again() {
        let mut h = Harness::start(100, Start::default());
        assert_eq!(h.attaches(), 1);
        assert_eq!(h.since(0), 100);
        assert_eq!(h.types(0), SYNC);

        // Nothing answers for 1.5 s: the same three, with new ids, on the
        // same attachment.
        h.advance(APP_SYNC_TIMEOUT - Duration::from_millis(1));
        assert_eq!(h.writes(0).len(), 3);
        h.advance(Duration::from_millis(1));
        assert_eq!(h.attaches(), 1);
        assert_eq!(h.types(0)[3..], SYNC);
        let ids: HashSet<String> = h.writes(0).iter().map(|v| v["id"].to_string()).collect();
        assert_eq!(ids.len(), 6, "new ids");
        assert!(h.notices().iter().any(|n| n.contains("sending them again")));

        // Unanswered again: the attachment goes, and the driver attaches
        // again through the reconnect path (status, then a pause).
        h.advance(APP_SYNC_TIMEOUT);
        assert!(!h.is_open(0));
        assert!(h.notices().iter().any(|n| n.contains("attaching again")));
        assert!(
            h.seen
                .iter()
                .any(|u| matches!(u, Update::State(ConnState::Reconnecting { offset: 100 })))
        );
        assert_eq!(h.pipe.statuses.load(Ordering::SeqCst), 2);
        h.advance(RETRY_MAX);
        assert_eq!(h.attaches(), 2);
        assert_eq!(h.since(1), 100);
        assert_eq!(h.types(1), SYNC);

        // An answer to one of them (pi reads this attachment) stops the
        // watchdog; the snapshot may take its time.
        let state = h.id_of(1, "get_state");
        h.output(1, response(&state, "get_state", json!({})));
        h.advance(APP_SYNC_TIMEOUT * 4);
        assert_eq!(h.attaches(), 2);
        assert_eq!(h.writes(1).len(), 3);
        // The first answer to any get_messages syncs, even one written to
        // the first attachment.
        let first = h.id_of(0, "get_messages");
        h.output(1, response(&first, "get_messages", json!({"messages": []})));
        assert!(h.seen.iter().any(|u| matches!(u, Update::Reset { .. })));
        assert_eq!(h.attaches(), 2);
    }

    /// A transcript synced before resumes from its offset: no status
    /// before attaching, no snapshot, every line from there applied.
    #[test]
    fn a_resumed_transcript_applies_the_lines_from_its_offset() {
        let mut sync = SyncState::with_prefix("old");
        // A command sent before switching away, answered after the offset.
        let stats = sync.prepare(command::get_session_stats());
        let stats: Value = serde_json::from_slice(&stats).unwrap();
        let start = Start {
            sync: Rc::new(RefCell::new(sync)),
            resume: Some(1000),
        };
        let mut h = Harness::start(1200, start);
        assert_eq!(h.attaches(), 1);
        assert_eq!(h.since(0), 1000);
        assert_eq!(h.types(0), ["get_state", "get_session_stats"]);
        assert!(
            matches!(h.seen.first(), Some(Update::Resumed)),
            "{:?}",
            h.seen
        );
        assert!(!h.seen.iter().any(|u| matches!(u, Update::State(_))));
        // The check ran alongside, and found the offset fine.
        assert_eq!(h.pipe.statuses.load(Ordering::SeqCst), 1);
        assert!(h.is_open(0));

        let line = json!({"type": "agent_start"});
        let len = line.to_string().len() as u64 + 1;
        h.output(0, line);
        let id = stats["id"].as_str().unwrap();
        h.output(0, response(id, "get_session_stats", json!({})));
        let lines = h
            .seen
            .iter()
            .filter(|u| matches!(u, Update::Line(_)))
            .count();
        assert_eq!(lines, 2, "{:?}", h.seen);
        assert!(h.seen.contains(&Update::Offset(1000 + len)));
        assert!(!h.seen.iter().any(|u| matches!(u, Update::Reset { .. })));
        // Its dialogs are in it: the output before the offset is not read.
        assert_eq!(h.pipe.logs.load(Ordering::SeqCst), 0);
        assert!(!h.seen.iter().any(|u| matches!(u, Update::Dialogs(_))));
        // No watchdog without sync commands.
        h.advance(APP_SYNC_TIMEOUT * 4);
        assert_eq!(h.attaches(), 1);
        assert_eq!(h.writes(0).len(), 2);
    }

    /// Falls back to a snapshot at the end of the output when a resumed
    /// transcript's offset is too far behind, or past the end.
    #[test]
    fn a_resumed_transcript_too_far_behind_or_past_the_end_syncs_again() {
        for (output, offset) in [(1000 + MAX_CATCH_UP + 1, 1000), (500, 1000)] {
            let start = Start {
                sync: Rc::default(),
                resume: Some(offset),
            };
            let mut h = Harness::start(output, start);
            assert_eq!(h.attaches(), 2, "{output}: {:?}", h.seen);
            assert!(!h.is_open(0));
            assert_eq!(h.since(0), offset);
            assert_eq!(h.since(1), output, "attached at the end");
            assert_eq!(h.types(1), SYNC, "a snapshot");
            assert!(
                h.seen
                    .iter()
                    .any(|u| matches!(u, Update::State(ConnState::Connecting)))
            );
            assert!(
                h.notices()
                    .iter()
                    .any(|n| n.ends_with("loading the transcript again")),
                "{:?}",
                h.notices()
            );
            let id = h.id_of(1, "get_messages");
            h.output(1, response(&id, "get_messages", json!({"messages": []})));
            assert!(h.seen.iter().any(|u| matches!(u, Update::Reset { .. })));
            // As on a first open, the dialogs before the new position
            // follow the snapshot (none here: the output cannot be read).
            assert_eq!(h.pipe.logs.load(Ordering::SeqCst), 1);
            assert!(h.seen.contains(&Update::Dialogs(DialogScan::default())));
        }
    }

    /// An attachment past the end ends at once (babysit: "resume offset is
    /// beyond output end"); the status after it says the session restarted.
    #[test]
    fn output_shorter_than_the_offset_syncs_again() {
        let mut h = Harness::start(100, Start::default());
        let id = h.id_of(0, "get_messages");
        h.output(0, response(&id, "get_messages", json!({"messages": []})));
        let after = 100
            + response(&id, "get_messages", json!({"messages": []}))
                .to_string()
                .len() as u64
            + 1;
        // The session restarts with less output; the attachment ends.
        h.pipe.output_bytes.store(10, Ordering::SeqCst);
        h.pipe.attaches.lock().unwrap()[0].out = None;
        h.run();
        assert_eq!(h.attaches(), 2);
        assert_eq!(h.since(1), 10);
        assert_eq!(h.types(1), SYNC);
        assert!(
            h.notices()
                .iter()
                .any(|n| n.contains(&format!("before offset {after}")))
        );
    }

    #[test]
    fn other_clients_long_responses_are_skipped_unparsed() {
        let mut s = SyncState::with_prefix("c");
        s.resume();
        let big = "x".repeat(BIG_LINE);
        // Another client's snapshot, cut off (not valid JSON): parsing it
        // would apply it as a text line.
        let other = format!(
            r#"{{"id":"other-1","type":"response","command":"get_messages","success":true,"data":{{"messages":["{big}"#
        );
        assert_eq!(response_id(other.as_bytes()), Some("other-1"));
        assert_eq!(s.on_frame(other.as_bytes()), None);
        assert_eq!(s.skipped, 1);
        // Ours is parsed.
        let mine = s.prepare(command::get_messages());
        let id = serde_json::from_slice::<Value>(&mine).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let ours = response(&id, "get_messages", json!({"messages": [big]})).to_string();
        assert!(matches!(s.on_frame(ours.as_bytes()), Some(Update::Line(_))));
        // A short one is parsed (and ignored as another client's), and a
        // long line that is not a response is applied.
        let short = response("other-2", "get_state", json!({})).to_string();
        assert_eq!(s.on_frame(short.as_bytes()), None);
        let long = json!({"type": "message_update", "text": big}).to_string();
        assert!(s.on_frame(long.as_bytes()).is_some());
        assert_eq!(s.skipped, 1);
    }

    #[test]
    fn response_ids_are_read_from_the_first_keys() {
        let id = |s: &str| response_id(s.as_bytes()).map(str::to_owned);
        assert_eq!(
            id(r#"{"id":"a-1","type":"response","data":{}}"#),
            Some("a-1".into())
        );
        assert_eq!(
            id(r#"{ "type" : "response", "id" : "a-2" }"#),
            Some("a-2".into())
        );
        assert_eq!(
            id(r#"{"success":true,"type":"response","id":"a-3"}"#),
            Some("a-3".into())
        );
        // Not before the first nested value, not a response, escaped, or
        // not JSON: parsed instead.
        assert_eq!(
            id(r#"{"type":"response","data":{"id":"x"},"id":"a-4"}"#),
            None
        );
        assert_eq!(id(r#"{"id":"a-5","type":"message_update"}"#), None);
        assert_eq!(id(r#"{"id":"a\"6","type":"response"}"#), None);
        assert_eq!(id("fake-pi: ready"), None);
        assert_eq!(id(r#"{"id":"a-7","#), None);
    }
}
