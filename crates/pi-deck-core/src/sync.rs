//! Opening a session without lost or duplicated events (plan decision 5).
//!
//! 1. `status` gives the output size O.
//! 2. Attach from O; every byte read advances the offset.
//! 3. Send `get_state` and `get_messages`. Lines read before the
//!    `get_messages` response are dropped (the snapshot already contains
//!    them); the transcript is rebuilt from its messages; every later line is
//!    applied.
//! 4. A `message_update` for a run already streaming creates a placeholder
//!    (see the reducer).
//! 5. When the attach ends while the session still runs, attach again from
//!    the current offset. When the session stopped, report it.
//!
//! [`SyncState`] is the pure part; [`run_session`] drives it over a
//! [`Transport`].

use std::collections::HashSet;
use std::time::Duration;

use anyhow::{Context as _, Result};
use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender};
use futures::future::{Either, select};
use futures::{AsyncReadExt, AsyncWriteExt, StreamExt, pin_mut};
use serde_json::Value;

use crate::framing::Framer;
use crate::protocol::{Kind, Line, command};
use crate::reducer::{NoticeLevel, Transcript, apply};
use crate::transport::{SessionRef, SessionStatus, Transport};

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
    /// Applies an update to a transcript.
    pub fn apply_to(&self, t: &mut Transcript) {
        match self {
            Update::Reset { messages } => t.reset_from_messages(messages),
            Update::Line(l) => apply(t, l),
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
            Update::Tail {
                start,
                output_bytes,
            } => t.push_notice(
                NoticeLevel::Info,
                if *start == 0 {
                    format!("read-only: showing the whole output ({output_bytes} bytes)")
                } else {
                    format!(
                        "read-only: showing the output from byte {start} of {output_bytes} \
                         (earlier output is not shown)"
                    )
                },
            ),
            Update::Offset(_) | Update::LogLine(_) => {}
        }
    }
}

/// `exited, exit code 0`-style description of a stopped session.
pub fn exit_text(s: &SessionStatus) -> String {
    let state = match &s.state {
        crate::transport::SessionState::Running => "running".to_owned(),
        crate::transport::SessionState::Stopped(s) => s.clone(),
    };
    let code = s
        .exit_code
        .map(|c| format!(", exit code {c}"))
        .unwrap_or_default();
    format!("{state}{code}")
}

/// Command ids and the sync phase.
#[derive(Debug, Clone)]
pub struct SyncState {
    next_id: u64,
    sent: HashSet<String>,
    messages_id: Option<String>,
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
    pub fn new() -> Self {
        Self {
            next_id: 1,
            sent: HashSet::new(),
            messages_id: None,
            synced: false,
            dropped: 0,
        }
    }

    pub fn is_synced(&self) -> bool {
        self.synced
    }

    /// Assigns an id (`pd-<n>`) unless the command has one, records it as
    /// ours and returns the JSONL bytes to write.
    pub fn prepare(&mut self, mut cmd: Value) -> Vec<u8> {
        let id = match cmd.get("id").and_then(Value::as_str) {
            Some(id) => id.to_owned(),
            None => {
                let id = format!("pd-{}", self.next_id);
                self.next_id += 1;
                if cmd.get("type").and_then(Value::as_str) != Some("extension_ui_response") {
                    cmd["id"] = Value::String(id.clone());
                }
                id
            }
        };
        if cmd.get("type").and_then(Value::as_str) == Some("get_messages")
            && self.messages_id.is_none()
            && !self.synced
        {
            self.messages_id = Some(id.clone());
        }
        self.sent.insert(id);
        let mut bytes = serde_json::to_vec(&cmd).expect("serializable");
        bytes.push(b'\n');
        bytes
    }

    /// Commands to send right after attaching for the first time.
    pub fn sync_commands(&mut self) -> Vec<Vec<u8>> {
        vec![
            self.prepare(command::get_state()),
            self.prepare(command::get_messages()),
        ]
    }

    /// Classifies one line read from the session.
    pub fn on_line(&mut self, line: Line) -> Option<Update> {
        if let Line::Json(r) = &line
            && let Kind::Response(resp) = &r.kind
        {
            match &resp.id {
                Some(id) if !self.sent.contains(id) => return None, // another client's
                Some(id) if Some(id) == self.messages_id.as_ref() && !self.synced => {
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

/// Drives one session until `commands` closes or the session stops.
///
/// Commands from `commands` are written to the session (ids assigned by
/// [`SyncState::prepare`]); updates go to `updates`. Connection changes are
/// reported as [`Update::State`]; an error is also reported as
/// [`ConnState::Error`].
pub async fn run_session<T: Transport>(
    transport: &T,
    session: SessionRef,
    commands: UnboundedReceiver<Value>,
    updates: UnboundedSender<Update>,
) -> Result<()> {
    let result = drive(transport, session, commands, &updates).await;
    if let Err(e) = &result {
        let _ = updates.unbounded_send(Update::State(ConnState::Error(format!("{e:#}"))));
    }
    result
}

async fn drive<T: Transport>(
    transport: &T,
    session: SessionRef,
    mut commands: UnboundedReceiver<Value>,
    updates: &UnboundedSender<Update>,
) -> Result<()> {
    let send = |u: Update| {
        let _ = updates.unbounded_send(u);
    };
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
    let mut sync = SyncState::new();
    let mut framer = Framer::new(status.output_bytes);
    let mut first = true;
    let mut reconnecting = false;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let mut att = transport
            .attach(&session, framer.offset())
            .context("attach failed")?;
        if first {
            for bytes in sync.sync_commands() {
                att.writer
                    .write_all(&bytes)
                    .await
                    .context("sending get_state / get_messages failed")?;
            }
            att.writer.flush().await.context("flush failed")?;
            first = false;
        } else if reconnecting {
            reconnecting = false;
            send(Update::State(if sync.is_synced() {
                ConnState::Live
            } else {
                ConnState::Connecting
            }));
        }
        loop {
            let event = {
                let read = att.reader.read(&mut buf);
                let cmd = commands.next();
                pin_mut!(read, cmd);
                match select(read, cmd).await {
                    Either::Left((r, _)) => Either::Left(r),
                    Either::Right((c, _)) => Either::Right(c),
                }
            };
            match event {
                Either::Left(Ok(0)) | Either::Left(Err(_)) => break,
                Either::Left(Ok(n)) => {
                    for frame in framer.push(&buf[..n]) {
                        if let Some(u) = sync.on_line(Line::parse(&frame.bytes)) {
                            send(u);
                        }
                    }
                    send(Update::Offset(framer.offset()));
                }
                Either::Right(Some(cmd)) => {
                    let bytes = sync.prepare(cmd);
                    // A failed write means the attachment broke; the read
                    // side sees EOF next and we reattach. The command is
                    // reported as not sent.
                    let ok = att.writer.write_all(&bytes).await.is_ok()
                        && att.writer.flush().await.is_ok();
                    if !ok {
                        send(Update::Notice {
                            level: NoticeLevel::Error,
                            text: "command not sent: connection lost".into(),
                        });
                    }
                }
                Either::Right(None) => return Ok(()), // the UI closed the session
            }
        }
        drop(att);
        let status = transport.status(&session).await;
        if matches!(&status, Ok(s) if !s.is_running()) {
            if let Ok(s) = status {
                send(Update::State(ConnState::Exited(s)));
            }
            return Ok(());
        }
        if !reconnecting {
            reconnecting = true;
            send(Update::State(ConnState::Reconnecting {
                offset: framer.offset(),
            }));
        }
        match status {
            Ok(_) => {
                async_io::Timer::after(Duration::from_millis(300)).await;
            }
            Err(e) => {
                send(Update::Notice {
                    level: NoticeLevel::Warning,
                    text: format!("status failed, retrying: {e:#}"),
                });
                async_io::Timer::after(Duration::from_secs(2)).await;
            }
        };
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
        let mut s = SyncState::new();
        let cmds = s.sync_commands();
        let state: Value = serde_json::from_slice(&cmds[0]).unwrap();
        let msgs: Value = serde_json::from_slice(&cmds[1]).unwrap();
        assert_eq!(state["id"], "pd-1");
        assert_eq!(msgs["id"], "pd-2");

        assert_eq!(s.on_line(line(json!({"type":"agent_start"}))), None);
        assert!(matches!(
            s.on_line(line(json!({"id":"pd-1","type":"response","command":"get_state","success":true,"data":{}}))),
            Some(Update::Line(_))
        ));
        assert_eq!(
            s.on_line(line(
                json!({"id":"other-9","type":"response","command":"prompt","success":true})
            )),
            None
        );
        let u = s.on_line(line(json!({"id":"pd-2","type":"response","command":"get_messages","success":true,"data":{"messages":[{"role":"user","content":"x"}]}})));
        assert!(matches!(u, Some(Update::Reset { messages }) if messages.len() == 1));
        assert!(s.is_synced());
        assert!(matches!(
            s.on_line(line(json!({"type":"agent_end"}))),
            Some(Update::Line(_))
        ));
        assert_eq!(s.dropped, 1);
    }

    #[test]
    fn extension_ui_response_keeps_request_id() {
        let mut s = SyncState::new();
        let b = s.prepare(command::extension_ui_cancel("uuid-1"));
        let v: Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(v["id"], "uuid-1");
        assert_eq!(*b.last().unwrap(), b'\n');
    }
}
