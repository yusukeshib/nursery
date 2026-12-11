//! Read-only views: the replay of sessions nursery does not control, or no
//! longer controls.
//!
//! `pi_rpc` sessions (pi RPC sessions nursery did not start) and deck sessions that no
//! longer run show their transcript, plain processes their log, all read
//! with `babysit log --raw --since S` ([`crate::transport::Transport::log`]),
//! which has no way to write to the session. Reading starts near the end of
//! the output: S = max(0, output_bytes - window), with a window of
//! [`TRANSCRIPT_STEP_BYTES`] for transcripts (more is read on demand with
//! [`fetch_earlier`]) and [`TAIL_BYTES`] for logs; when S > 0 the partial
//! first line is dropped. There is no `get_messages` snapshot: every later
//! line is applied as it comes.
//!
//! A running session is followed (`--follow`) until it exits. A session
//! whose list row says it does not run (exited, killed, dead) is read to the
//! current end only: `babysit log --follow` of a dead session never ends.
//!
//! [`TailReader`], [`strip_ansi`] and [`LogBuffer`] are pure; [`run_tail`]
//! drives them over a [`Transport`].

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context as _, Result};
use futures::AsyncReadExt as _;
use futures::channel::mpsc::UnboundedSender;
use futures::future::{Either, FutureExt as _, select};
use futures::pin_mut;
use schemars::JsonSchema;
use serde::Serialize;
use serde_json::Value;

use crate::framing::{Frame, Framer};
use crate::pi::reducer::NoticeLevel;
use crate::pi::sync::{
    ConnState, EndSignal, RETRY_MIN, Update, ended, next_delay, status_with_retries,
};
use crate::transport::{SessionRef, SessionStatus, Transport};
use crate::ui::data::const_str;

/// Bytes of a Log line kept (the rest is dropped; the Log view shows
/// [`MAX_LINE_CHARS`] characters anyway).
pub const MAX_LOG_LINE_BYTES: usize = 64 * 1024;

/// How much of the existing output a read-only Log view reads.
pub const TAIL_BYTES: u64 = 1024 * 1024;

/// How much a read-only transcript reads first, and then per step when the
/// user scrolls to the top ([`fetch_earlier`]). A full 6 MB log takes
/// about 8 s over ts://; 256 KiB shows within a second.
pub const TRANSCRIPT_STEP_BYTES: u64 = 256 * 1024;

/// Where a read-only view starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TailStart {
    /// S = max(0, output_bytes - [`TAIL_BYTES`]): the first byte shown.
    pub start: u64,
    /// The offset to read from: S - 1 when S > 0 (see [`TailReader`]),
    /// else 0.
    pub since: u64,
    /// Drop everything up to and including the first LF read.
    pub skip_first_line: bool,
}

/// The start of a read-only view of a session with `output_bytes` of
/// output.
///
/// When S > 0 reading starts one byte early, at S - 1, and the first line
/// read is dropped: if byte S - 1 is a LF, that line is empty and the line
/// starting at S is kept whole; otherwise the line containing S is partial
/// and goes.
pub fn tail_start(output_bytes: u64) -> TailStart {
    tail_start_within(output_bytes, TAIL_BYTES)
}

/// [`tail_start`] reading at most `window` bytes.
pub fn tail_start_within(output_bytes: u64, window: u64) -> TailStart {
    let start = output_bytes.saturating_sub(window);
    TailStart {
        start,
        since: start.saturating_sub(1),
        skip_first_line: start > 0,
    }
}

/// Frames a read-only stream from a [`TailStart`], dropping the partial
/// first line. Counts every byte (the offset to resume from).
#[derive(Debug, Clone)]
pub struct TailReader {
    framer: Framer,
    skip: bool,
}

impl TailReader {
    pub fn new(start: TailStart) -> Self {
        Self {
            framer: Framer::new(start.since),
            skip: start.skip_first_line,
        }
    }

    /// A reader that keeps at most `max` bytes of a line (see
    /// [`Framer::with_max_line`]).
    pub fn with_max_line(start: TailStart, max: usize) -> Self {
        Self {
            framer: Framer::with_max_line(start.since, max),
            skip: start.skip_first_line,
        }
    }

    /// Offset after every byte pushed so far; resume reading here.
    pub fn offset(&self) -> u64 {
        self.framer.offset()
    }

    /// Feeds bytes; returns the complete lines to show.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<Frame> {
        let mut frames = self.framer.push(chunk);
        if self.skip && !frames.is_empty() {
            frames.remove(0);
            self.skip = false;
        }
        frames
    }
}

/// Terminal output as plain text: escape sequences (CSI, OSC, DCS, ...)
/// and control characters are removed; a carriage return moves back to the
/// line start and later characters overwrite earlier ones, a backspace
/// moves back one character, as a terminal shows them.
pub fn strip_ansi(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let mut line: Vec<char> = Vec::new();
    let mut cursor = 0usize;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => match chars.next() {
                // CSI: parameters and intermediates up to a final byte.
                Some('[') => {
                    for x in chars.by_ref() {
                        if ('@'..='~').contains(&x) {
                            break;
                        }
                    }
                }
                // OSC, DCS, SOS, PM, APC: a string up to BEL or ST (ESC \).
                Some(']' | 'P' | 'X' | '^' | '_') => {
                    while let Some(x) = chars.next() {
                        if x == '\u{7}' {
                            break;
                        }
                        if x == '\u{1b}' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                // Character set selection takes one more character.
                Some('(' | ')' | '*' | '+') => {
                    chars.next();
                }
                _ => {}
            },
            '\r' => cursor = 0,
            '\u{8}' => cursor = cursor.saturating_sub(1),
            '\t' => put(&mut line, &mut cursor, '\t'),
            c if c.is_control() => {}
            c => put(&mut line, &mut cursor, c),
        }
    }
    line.into_iter().collect()
}

fn put(line: &mut Vec<char>, cursor: &mut usize, c: char) {
    if *cursor < line.len() {
        line[*cursor] = c;
    } else {
        line.push(c);
    }
    *cursor += 1;
}

/// The Log view's lines: the last [`LogBuffer::cap`] lines, each at most
/// [`MAX_LINE_CHARS`] characters.
#[derive(Debug, Clone)]
pub struct LogBuffer {
    lines: VecDeque<(u64, String)>,
    /// Unique per buffer made in the process (see [`Self::revision`]).
    id: u64,
    next_key: u64,
    cap: usize,
    /// Lines dropped from the front so far.
    pub dropped: u64,
}

/// Lines kept by default.
pub const LOG_LINES: usize = 5000;
/// Longer lines are cut (with `…`).
pub const MAX_LINE_CHARS: usize = 2000;

impl Default for LogBuffer {
    fn default() -> Self {
        Self::new(LOG_LINES)
    }
}

impl LogBuffer {
    pub fn new(cap: usize) -> Self {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        Self {
            lines: VecDeque::new(),
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            next_key: 0,
            cap: cap.max(1),
            dropped: 0,
        }
    }

    pub fn cap(&self) -> usize {
        self.cap
    }

    /// Changes whenever the lines do; differs between buffers (a buffer
    /// and its clones aside).
    pub fn revision(&self) -> (u64, u64) {
        (self.id, self.next_key)
    }

    pub fn len(&self) -> usize {
        self.lines.len()
    }

    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }

    pub fn push(&mut self, text: String) {
        let text = if text.chars().count() > MAX_LINE_CHARS {
            let mut t: String = text.chars().take(MAX_LINE_CHARS).collect();
            t.push('…');
            t
        } else {
            text
        };
        self.lines.push_back((self.next_key, text));
        self.next_key += 1;
        while self.lines.len() > self.cap {
            self.lines.pop_front();
            self.dropped += 1;
        }
    }

    /// `$.log` as JSON (see [`Self::data`]).
    pub fn to_value(&self) -> Value {
        serde_json::to_value(self.data(true)).expect("the log serializes")
    }

    /// `$.log`, with its `lines` only when `with_lines` (else none, the
    /// counts stay).
    pub fn data(&self, with_lines: bool) -> LogData<'_> {
        let lines = if with_lines {
            self.lines
                .iter()
                .map(|(key, text)| LogLineData {
                    key: *key,
                    kind: LogLineKind,
                    text,
                })
                .collect()
        } else {
            Vec::new()
        };
        LogData {
            lines,
            count: self.lines.len(),
            dropped: self.dropped,
            truncated: self.dropped > 0,
        }
    }
}

const_str!(LogLineKind = "log_line");

/// `$.log`: the open process session's Log view.
#[derive(Debug, Serialize, JsonSchema)]
pub struct LogData<'a> {
    /// The last lines, escapes stripped.
    lines: Vec<LogLineData<'a>>,
    count: usize,
    /// Lines dropped from the front (at most 5000 are kept).
    dropped: u64,
    truncated: bool,
}

impl LogData<'static> {
    /// No log (no process is open).
    pub fn empty() -> Self {
        Self {
            lines: Vec::new(),
            count: 0,
            dropped: 0,
            truncated: false,
        }
    }
}

/// A line of a process's output.
#[derive(Debug, Serialize, JsonSchema)]
pub struct LogLineData<'a> {
    key: u64,
    kind: LogLineKind,
    text: &'a str,
}

/// The lines of a session's output before `until`, reading from about
/// `from`: every complete line that starts at or after the first line
/// boundary at `from` and starts before `until`.
///
/// A read-only view that started reading at `until` (see [`tail_start`])
/// dropped exactly the lines starting before `until`, so these frames are
/// what it lacks. Reads without `--follow`, so it ends at the current end
/// of the output even when no line starts after `until` yet. Never writes
/// to the session.
pub async fn fetch_earlier<T: Transport>(
    transport: &T,
    session: &SessionRef,
    from: u64,
    until: u64,
) -> Result<Vec<Frame>> {
    let start = TailStart {
        start: from,
        since: from.saturating_sub(1),
        skip_first_line: from > 0,
    };
    let mut reader = TailReader::new(start);
    let mut log = transport
        .log(session, reader.offset(), false)
        .context("babysit log failed")?;
    let mut buf = vec![0u8; 64 * 1024];
    let mut out = Vec::new();
    loop {
        match log.reader.read(&mut buf).await {
            Ok(0) => return Ok(out),
            Err(e) => return Err(e).context("reading earlier output"),
            Ok(n) => {
                for frame in reader.push(&buf[..n]) {
                    if frame.start >= until {
                        return Ok(out);
                    }
                    out.push(frame);
                }
            }
        }
    }
}

/// What a read-only view turns lines into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TailMode {
    /// pi RPC records for the reducer ([`Update::Frame`]).
    Transcript,
    /// Plain text without escapes ([`Update::LogLine`]).
    Log,
}

/// Reads a session's output read-only (or the receiver of `updates` goes
/// away): a running session until it exits, one that `end` already says
/// has ended only to the current end of its output. Reports
/// [`Update::Tail`] once reading starts, then lines, offsets and connection
/// states, as [`crate::pi::sync::run_session`] does. When `end` fires while
/// following, the rest of the output is read and the session reported as
/// exited with that status. Never writes to the session.
pub async fn run_tail<T: Transport>(
    transport: &T,
    session: SessionRef,
    mode: TailMode,
    end: EndSignal,
    updates: UnboundedSender<Update>,
) -> Result<()> {
    let result = drive_tail(transport, session, mode, end, &updates).await;
    if let Err(e) = &result {
        let _ = updates.unbounded_send(Update::State(ConnState::Error(format!("{e:#}"))));
    }
    result
}

/// Reads `log` into updates until it ends; false when the view went away.
async fn read_all(
    log: &mut crate::transport::LogStream,
    reader: &mut TailReader,
    mode: TailMode,
    buf: &mut [u8],
    send: &impl Fn(Update) -> bool,
) -> bool {
    loop {
        match log.reader.read(buf).await {
            Ok(0) | Err(_) => return true,
            Ok(n) => {
                if !push(reader, mode, &buf[..n], send) {
                    return false;
                }
            }
        }
    }
}

/// Turns bytes into updates; false when the view went away.
fn push(
    reader: &mut TailReader,
    mode: TailMode,
    bytes: &[u8],
    send: &impl Fn(Update) -> bool,
) -> bool {
    for frame in reader.push(bytes) {
        send(match mode {
            TailMode::Transcript => Update::Frame {
                bytes: frame.bytes,
                start: frame.start,
            },
            TailMode::Log => Update::LogLine(strip_ansi(&frame.bytes)),
        });
    }
    send(Update::Offset(reader.offset()))
}

async fn drive_tail<T: Transport>(
    transport: &T,
    session: SessionRef,
    mode: TailMode,
    mut end: EndSignal,
    updates: &UnboundedSender<Update>,
) -> Result<()> {
    let send = |u: Update| updates.unbounded_send(u).is_ok();
    send(Update::State(ConnState::Connecting));
    // Known to have ended (its list row): never follow it.
    let known_end = end.try_recv().ok().flatten();
    let status = status_with_retries(transport, &session, updates).await?;
    let start = match mode {
        TailMode::Transcript => tail_start_within(status.output_bytes, TRANSCRIPT_STEP_BYTES),
        TailMode::Log => tail_start(status.output_bytes),
    };
    let mut reader = match mode {
        TailMode::Transcript => TailReader::new(start),
        TailMode::Log => TailReader::with_max_line(start, MAX_LOG_LINE_BYTES),
    };
    let mut buf = vec![0u8; 64 * 1024];
    let exited = |s: SessionStatus, offset: u64| {
        Update::State(ConnState::Exited(SessionStatus {
            output_bytes: offset,
            ..s
        }))
    };
    let tail = Update::Tail {
        start: start.start,
        output_bytes: status.output_bytes,
    };
    if let Some(s) = known_end.or_else(|| (!status.is_running()).then(|| status.clone())) {
        // Not running: read what there is, without following.
        let mut log = transport
            .log(&session, reader.offset(), false)
            .context("babysit log failed")?;
        if send(tail) && read_all(&mut log, &mut reader, mode, &mut buf, &send).await {
            send(exited(s, reader.offset()));
        }
        return Ok(());
    }
    let end = ended(end).fuse();
    pin_mut!(end);
    let mut first = Some(tail);
    let mut reconnecting = false;
    let mut delay = RETRY_MIN;
    loop {
        let mut log = transport
            .log(&session, reader.offset(), true)
            .context("babysit log failed")?;
        if let Some(tail) = first.take() {
            if !send(tail) {
                return Ok(());
            }
        } else if reconnecting {
            reconnecting = false;
            send(Update::State(ConnState::Live));
        }
        let before = reader.offset();
        let ended = loop {
            let read = log.reader.read(&mut buf);
            let event = match select(read, &mut end).await {
                Either::Left((r, _)) => Either::Left(r),
                Either::Right((s, _)) => Either::Right(s),
            };
            match event {
                Either::Left(Ok(0) | Err(_)) => break None,
                Either::Left(Ok(n)) => {
                    if !push(&mut reader, mode, &buf[..n], &send) {
                        return Ok(()); // the view went away
                    }
                }
                Either::Right(s) => break Some(s),
            }
        };
        drop(log);
        if let Some(s) = ended {
            // The list says it ended: read the rest without following.
            let mut log = transport
                .log(&session, reader.offset(), false)
                .context("babysit log failed")?;
            if read_all(&mut log, &mut reader, mode, &mut buf, &send).await {
                send(exited(s, reader.offset()));
            }
            return Ok(());
        }
        delay = next_delay(delay, reader.offset() > before);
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
                offset: reader.offset(),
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
        let timer = async_io::Timer::after(wait);
        if let Either::Right((s, _)) = select(timer, &mut end).await {
            send(exited(s, reader.offset()));
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pi::reducer::{Transcript, apply};
    use crate::pi::rpc::Line;
    use serde_json::json;

    fn texts(frames: &[Frame]) -> Vec<String> {
        frames
            .iter()
            .map(|f| String::from_utf8(f.bytes.clone()).unwrap())
            .collect()
    }

    #[test]
    fn tail_start_reads_the_last_window() {
        assert_eq!(
            tail_start(1000),
            TailStart {
                start: 0,
                since: 0,
                skip_first_line: false
            }
        );
        assert_eq!(tail_start(TAIL_BYTES).start, 0);
        let t = tail_start(20 * 1024 * 1024);
        assert_eq!(t.start, 20 * 1024 * 1024 - TAIL_BYTES);
        assert_eq!(t.since, t.start - 1);
        assert!(t.skip_first_line);
    }

    #[test]
    fn drops_the_partial_first_line() {
        let stream = b"first line\nsecond line\nthird\n";
        // S falls inside "second line": it is dropped, "third" stays.
        let s = 14u64;
        let start = TailStart {
            start: s,
            since: s - 1,
            skip_first_line: true,
        };
        let mut r = TailReader::new(start);
        let frames = r.push(&stream[(s - 1) as usize..]);
        assert_eq!(texts(&frames), ["third"]);
        assert_eq!(r.offset(), stream.len() as u64);

        // S right after a LF: the line starting at S is kept whole.
        let s = 11u64;
        let mut r = TailReader::new(TailStart {
            start: s,
            since: s - 1,
            skip_first_line: true,
        });
        let mut out = Vec::new();
        // Byte by byte: the skip applies to the first frame only.
        for b in &stream[(s - 1) as usize..] {
            out.extend(r.push(std::slice::from_ref(b)));
        }
        assert_eq!(texts(&out), ["second line", "third"]);

        // S = 0: nothing is dropped.
        let mut r = TailReader::new(tail_start(stream.len() as u64));
        assert_eq!(texts(&r.push(stream)).len(), 3);
    }

    #[test]
    fn strips_escapes_and_applies_carriage_returns() {
        assert_eq!(
            strip_ansi(b"\x1b[32mline 1\x1b[0m progress\r done 1\r"),
            " done 1progress"
        );
        assert_eq!(strip_ansi(b"\x1b]0;title\x07ok"), "ok");
        assert_eq!(
            strip_ansi(b"\x1b]8;;http://x\x1b\\link\x1b]8;;\x1b\\"),
            "link"
        );
        assert_eq!(strip_ansi(b"\x1b(Bab\x08c\x1b[2K\x1b[?25l"), "ac");
        assert_eq!(strip_ansi(b"a\tb\x00\x07c"), "a\tbc");
        assert_eq!(strip_ansi("é".as_bytes()), "é");
        assert_eq!(strip_ansi(b"bad \xff utf8"), "bad \u{fffd} utf8");
    }

    #[test]
    fn log_buffer_caps_lines() {
        let mut b = LogBuffer::new(3);
        for i in 0..5 {
            b.push(format!("l{i}"));
        }
        let v = b.to_value();
        let lines = v["lines"].as_array().unwrap();
        assert_eq!(lines.len(), 3);
        assert_eq!(
            lines[0],
            json!({"key": 2, "kind": "log_line", "text": "l2"})
        );
        assert_eq!(v["dropped"], 2);
        assert_eq!(v["truncated"], true);
        b.push("x".repeat(MAX_LINE_CHARS + 10));
        let last = b.to_value()["lines"][2]["text"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(last.chars().count(), MAX_LINE_CHARS + 1);
        assert!(last.ends_with('…'));
    }

    /// A recorded pi session read read-only from the middle of a line, as a
    /// subagent seen by someone else: the other client's commands are not
    /// in the stream, only pi's events and its responses to them.
    #[test]
    fn replays_a_recorded_stream_from_a_tail() {
        let stream: &[u8] = include_bytes!("../tests/fixtures/pi-session-tools.jsonl");
        // Start in the middle of the first `message_update` line after the
        // first prompt response.
        let needle = b"\"message_update\"";
        let anchor = stream
            .windows(needle.len())
            .position(|w| w == needle)
            .unwrap();
        let s = anchor as u64 + 3;
        let start = TailStart {
            start: s,
            since: s - 1,
            skip_first_line: true,
        };
        let mut reader = TailReader::new(start);
        let mut t = Transcript::new();
        let mut lines = 0;
        // Uneven chunks.
        for chunk in stream[start.since as usize..].chunks(777) {
            for f in reader.push(chunk) {
                let line = Line::parse(&f.bytes);
                assert!(
                    matches!(line, Line::Json(_)),
                    "every kept line is whole JSON"
                );
                apply(&mut t, &line);
                lines += 1;
            }
        }
        assert_eq!(reader.offset(), stream.len() as u64);
        let full = stream
            .split(|b| *b == b'\n')
            .filter(|l| !l.is_empty())
            .count();
        let before = stream[..s as usize].split(|b| *b == b'\n').count();
        assert_eq!(lines, full - before, "only the cut line is dropped");

        let v = t.to_value();
        let items = v["items"].as_array().unwrap();
        // The cut assistant message was already streaming: a placeholder
        // that its message_end completed.
        let assistants: Vec<&Value> = items.iter().filter(|i| i["kind"] == "assistant").collect();
        assert!(!assistants.is_empty());
        assert!(
            assistants.iter().all(|a| a["streaming"] == false),
            "{assistants:#?}"
        );
        assert!(items.iter().any(|i| i["kind"] == "tool"));
        assert!(items.iter().any(|i| i["kind"] == "user"));
        // Nothing was misread as raw or plain text.
        assert!(
            !items.iter().any(|i| i["kind"] == "text"),
            "{:#?}",
            items
                .iter()
                .filter(|i| i["kind"] == "text")
                .collect::<Vec<_>>()
        );
        assert_eq!(v["streaming"], false, "the recording ends settled");
    }
}
