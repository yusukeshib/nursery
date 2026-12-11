//! Opening a deck session without lost or duplicated events.
//!
//! 1. `status` gives the output size O.
//! 2. Attach from O; every byte read advances the offset.
//! 3. Send `get_state` and `get_messages`. Lines read before a
//!    `get_messages` response are dropped (the snapshot already contains
//!    them); the transcript is rebuilt from its messages; every later line is
//!    applied. Until that response arrives, every attach sends the two again
//!    (the first ones may have been lost with the attachment).
//! 4. A `message_update` for a run already streaming creates a placeholder
//!    (see the reducer).
//! 5. When the attach ends while the session still runs, attach again from
//!    the current offset, sooner after progress and backing off while
//!    attaches end without output. When the session stopped, or the engine
//!    says it ended ([`EndSignal`]), report it.
//!
//! Commands ([`Command`]) are written only while attached; their reply says
//! whether the write succeeded. A command that arrives while not attached is
//! refused, never queued for a later attachment.
//!
//! [`SyncState`] is the pure part; [`run_session`] drives it over a
//! [`Transport`].

use std::collections::HashSet;
use std::future::Future;
use std::hash::{BuildHasher as _, Hasher as _};
use std::time::Duration;

use anyhow::{Context as _, Result};
use futures::channel::mpsc::{TryRecvError, UnboundedReceiver, UnboundedSender};
use futures::channel::oneshot;
use futures::future::{Either, FutureExt as _, select};
use futures::{AsyncReadExt, AsyncWriteExt, StreamExt, pin_mut};
use serde_json::Value;

use crate::framing::Framer;
use crate::pi::reducer::{NoticeLevel, Transcript, apply};
use crate::pi::rpc::{Kind, Line, command};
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
            Update::Offset(_) | Update::LogLine(_) => {}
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
    /// Lines dropped before the snapshot (for diagnostics and tests).
    pub dropped: u64,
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
            dropped: 0,
        }
    }

    pub fn is_synced(&self) -> bool {
        self.synced
    }

    /// Assigns an id unless the command has one, records it as ours and
    /// returns the JSONL bytes to write.
    pub fn prepare(&mut self, mut cmd: Value) -> Vec<u8> {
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
        self.sent.insert(id);
        let mut bytes = serde_json::to_vec(&cmd).expect("serializable");
        bytes.push(b'\n');
        bytes
    }

    /// Commands to send on every attach until synced.
    pub fn sync_commands(&mut self) -> Vec<Vec<u8>> {
        vec![
            self.prepare(command::get_state()),
            self.prepare(command::get_messages()),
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

    /// Classifies one line read from the session.
    pub fn on_line(&mut self, line: Line) -> Option<Update> {
        if let Line::Json(r) = &line
            && let Kind::Response(resp) = &r.kind
        {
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
                Some(_) => return Some(Update::Line(line)),
                None => {}
            }
        }
        if self.synced {
            Some(Update::Line(line))
        } else {
            self.dropped += 1;
            None
        }
    }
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
    let result = drive(transport, session, commands, end, &updates).await;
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
    commands: &mut UnboundedReceiver<Command>,
    end: &mut (impl Future<Output = SessionStatus> + Unpin),
) -> Pause {
    let mut timer = async_io::Timer::after(delay);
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
}

async fn drive<T: Transport>(
    transport: &T,
    session: SessionRef,
    mut commands: UnboundedReceiver<Command>,
    end: EndSignal,
    updates: &UnboundedSender<Update>,
) -> Result<()> {
    let send = |u: Update| {
        let _ = updates.unbounded_send(u);
    };
    let end = ended(end).fuse();
    pin_mut!(end);
    send(Update::State(ConnState::Connecting));
    send(Update::Notice {
        level: NoticeLevel::Info,
        text: format!("connecting to {} on {}", session.id, session.host),
    });
    let status = status_with_retries(transport, &session, updates).await?;
    if !status.is_running() {
        send(Update::State(ConnState::Exited(status)));
        return Ok(());
    }
    let exited = |s: SessionStatus, offset: u64| {
        Update::State(ConnState::Exited(SessionStatus {
            output_bytes: offset,
            ..s
        }))
    };
    let mut sync = SyncState::new();
    let mut framer = Framer::new(status.output_bytes);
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
        let mut first = Vec::new();
        if torn {
            first.push(b"\n".to_vec());
        }
        if !sync.is_synced() {
            first.extend(sync.sync_commands());
        }
        let mut attached = true;
        if !first.is_empty() {
            let mut ok = true;
            for bytes in &first {
                ok = ok && att.writer.write_all(bytes).await.is_ok();
            }
            ok = ok && att.writer.flush().await.is_ok();
            torn = !ok;
            attached = ok;
        }
        if attached && reconnecting {
            reconnecting = false;
            send(Update::State(if sync.is_synced() {
                ConnState::Live
            } else {
                ConnState::Connecting
            }));
        }
        while attached {
            let event = {
                let read = att.reader.read(&mut buf);
                let cmd = commands.next();
                pin_mut!(read, cmd);
                match select(select(read, cmd), &mut end).await {
                    Either::Left((Either::Left((r, _)), _)) => Event::Read(r),
                    Either::Left((Either::Right((c, _)), _)) => Event::Command(c),
                    Either::Right((s, _)) => Event::Ended(s),
                }
            };
            match event {
                Event::Read(Ok(0)) | Event::Read(Err(_)) => attached = false,
                Event::Read(Ok(n)) => {
                    let mut refresh = Vec::new();
                    for frame in framer.push(&buf[..n]) {
                        if let Some(u) = sync.on_line(Line::parse(&frame.bytes)) {
                            refresh.extend(sync.refresh_after(&u));
                            send(u);
                        }
                    }
                    send(Update::Offset(framer.offset()));
                    // Best effort: a failed write ends the attachment like
                    // any other, and the next attach reads on.
                    if !refresh.is_empty() {
                        let mut ok = true;
                        for bytes in &refresh {
                            ok = ok && att.writer.write_all(bytes).await.is_ok();
                        }
                        ok = ok && att.writer.flush().await.is_ok();
                        if !ok {
                            torn = true;
                            attached = false;
                        }
                    }
                }
                Event::Command(Some(cmd)) => {
                    let bytes = sync.prepare(cmd.rpc.clone());
                    let ok = att.writer.write_all(&bytes).await.is_ok()
                        && att.writer.flush().await.is_ok();
                    if ok {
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
        delay = next_delay(delay, framer.offset() > before);
        let status = transport.status(&session).await;
        if let Ok(s) = &status
            && !s.is_running()
        {
            send(Update::State(ConnState::Exited(s.clone())));
            return Ok(());
        }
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
        match pause(wait, &mut commands, &mut end).await {
            Pause::Elapsed => {}
            Pause::Closed => return Ok(()),
            Pause::Ended(s) => {
                send(exited(s, framer.offset()));
                return Ok(());
            }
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
}
