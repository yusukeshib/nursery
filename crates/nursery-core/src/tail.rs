//! Read-only views of sessions nursery does not control.
//!
//! `pi_rpc` sessions (e.g. pi-babysit subagents) show their transcript and
//! plain processes their log, both read with `babysit log --raw --follow
//! --since S` ([`crate::transport::Transport::log`]), which has no way to
//! write to the session. Reading starts near the end of the output:
//! S = max(0, output_bytes - [`TAIL_BYTES`]); when S > 0 the partial first
//! line is dropped. There is no `get_messages` snapshot: every later line is
//! applied as it comes.
//!
//! [`TailReader`], [`strip_ansi`] and [`LogBuffer`] are pure; [`run_tail`]
//! drives them over a [`Transport`].

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context as _, Result};
use futures::AsyncReadExt as _;
use futures::channel::mpsc::UnboundedSender;
use serde_json::{Value, json};

use crate::framing::{Frame, Framer};
use crate::reducer::NoticeLevel;
use crate::sync::{ConnState, Update, status_with_retries};
use crate::transport::{SessionRef, Transport};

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

    /// `$.log`: `lines` (`{key, kind: "log_line", text}`), `count`,
    /// `dropped` and `truncated` (lines were dropped from the front).
    pub fn to_value(&self) -> Value {
        json!({
            "lines": self
                .lines
                .iter()
                .map(|(k, t)| json!({"key": k, "kind": "log_line", "text": t}))
                .collect::<Vec<_>>(),
            "count": self.lines.len(),
            "dropped": self.dropped,
            "truncated": self.dropped > 0,
        })
    }
}

/// The lines of a session's output before `until`, reading from about
/// `from`: every complete line that starts at or after the first line
/// boundary at `from` and starts before `until`.
///
/// A read-only view that started reading at `until` (see [`tail_start`])
/// dropped exactly the lines starting before `until`, so these frames are
/// what it lacks. Never writes to the session.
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
        .log(session, reader.offset())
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

/// Follows a session's output read-only until it exits (or the receiver of
/// `updates` goes away). Reports [`Update::Tail`] once reading starts, then
/// lines, offsets and connection states, as [`crate::sync::run_session`]
/// does. Never writes to the session.
pub async fn run_tail<T: Transport>(
    transport: &T,
    session: SessionRef,
    mode: TailMode,
    updates: UnboundedSender<Update>,
) -> Result<()> {
    let result = drive_tail(transport, session, mode, &updates).await;
    if let Err(e) = &result {
        let _ = updates.unbounded_send(Update::State(ConnState::Error(format!("{e:#}"))));
    }
    result
}

async fn drive_tail<T: Transport>(
    transport: &T,
    session: SessionRef,
    mode: TailMode,
    updates: &UnboundedSender<Update>,
) -> Result<()> {
    let send = |u: Update| updates.unbounded_send(u).is_ok();
    send(Update::State(ConnState::Connecting));
    let status = status_with_retries(transport, &session, updates).await?;
    let start = match mode {
        TailMode::Transcript => tail_start_within(status.output_bytes, TRANSCRIPT_STEP_BYTES),
        TailMode::Log => tail_start(status.output_bytes),
    };
    let mut reader = TailReader::new(start);
    let mut buf = vec![0u8; 64 * 1024];
    let mut first = true;
    let mut reconnecting = false;
    loop {
        let mut log = transport
            .log(&session, reader.offset())
            .context("babysit log failed")?;
        if first {
            first = false;
            if !send(Update::Tail {
                start: start.start,
                output_bytes: status.output_bytes,
            }) {
                return Ok(());
            }
        } else if reconnecting {
            reconnecting = false;
            send(Update::State(ConnState::Live));
        }
        let before = reader.offset();
        loop {
            match log.reader.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    for frame in reader.push(&buf[..n]) {
                        let u = match mode {
                            TailMode::Transcript => Update::Frame(frame.bytes),
                            TailMode::Log => Update::LogLine(strip_ansi(&frame.bytes)),
                        };
                        send(u);
                    }
                    if !send(Update::Offset(reader.offset())) {
                        return Ok(()); // the view went away
                    }
                }
            }
        }
        let progressed = reader.offset() > before;
        drop(log);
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
        if let Err(e) = status {
            send(Update::Notice {
                level: NoticeLevel::Warning,
                text: format!("status failed, retrying: {e:#}"),
            });
        }
        // A log call that ends at once without output (e.g. it fails) is
        // retried slowly.
        let delay = if progressed { 300 } else { 2000 };
        async_io::Timer::after(Duration::from_millis(delay)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::Line;
    use crate::reducer::{Transcript, apply};

    fn texts(frames: &[Frame]) -> Vec<String> {
        frames
            .iter()
            .map(|f| String::from_utf8(f.bytes.clone()).unwrap())
            .collect()
    }

    #[test]
    fn tail_start_reads_the_last_8_mib() {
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
