//! The session list kept current with `babysit events` (one stream per
//! host) instead of polling `babysit list --all-hosts` (5 MB every 5 s for
//! about 5,000 sessions).
//!
//! `babysit events` prints `hello`, a `snapshot` of the host's sessions,
//! then `changed` (a whole session row) and `removed` (an id) as the
//! registry changes. [`HostSessions`] applies those lines; [`watch_host`]
//! follows one host and reconnects when its stream ends. A host whose stream
//! ends before `hello` while `babysit list` works there has no `events` (an
//! older babysit): its list is polled instead.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use futures::AsyncReadExt as _;
use futures::channel::mpsc::UnboundedSender;
use serde_json::Value;

use crate::framing::Framer;
use crate::transport::{SessionInfo, Transport};

/// How often a host without `babysit events` has its list polled. (Short in
/// tests.)
pub const LIST_POLL_INTERVAL: Duration = if cfg!(test) {
    Duration::from_millis(100)
} else {
    crate::sessions::POLL_INTERVAL
};
/// The first pause before a host's stream (or poll) is tried again.
const RETRY: Duration = if cfg!(test) {
    Duration::from_millis(100)
} else {
    Duration::from_secs(3)
};
/// The longest pause before a host's stream (or poll) is tried again.
const MAX_RETRY: Duration = Duration::from_secs(60);

/// What a host's event stream said.
#[derive(Debug, Clone, PartialEq)]
pub enum HostEvent {
    /// Every session of the host (replaces what was known).
    Snapshot(Vec<SessionInfo>),
    Changed(Box<SessionInfo>),
    Removed(String),
    /// The stream ended or could not start; the last rows are kept.
    Disconnected(String),
    /// The stream's first line: the host has `babysit events`.
    Hello,
}

/// Parses one `babysit events` line of `host`. Lines that change nothing
/// (`synced`, unknown types) give `None`.
pub fn parse_event(host: &str, line: &[u8]) -> Option<HostEvent> {
    let mut v: Value = serde_json::from_slice(line).ok()?;
    let row = |mut r: Value| {
        r["host"] = Value::String(host.to_owned());
        SessionInfo::from_value(r).ok()
    };
    // Rows are taken out of the parsed line, not copied.
    match v.get("type").and_then(Value::as_str)? {
        "snapshot" => match v.get_mut("sessions")?.take() {
            Value::Array(rows) => Some(HostEvent::Snapshot(
                rows.into_iter().filter_map(row).collect(),
            )),
            _ => None,
        },
        "changed" => row(v.get_mut("session")?.take()).map(|s| HostEvent::Changed(Box::new(s))),
        "removed" => Some(HostEvent::Removed(v.get("id")?.as_str()?.to_owned())),
        "hello" => Some(HostEvent::Hello),
        "error" => Some(HostEvent::Disconnected(
            v.get("message")
                .and_then(Value::as_str)
                .unwrap_or("error")
                .to_owned(),
        )),
        _ => None,
    }
}

/// Every host's sessions, by host and id. Rows are shared with the engine's
/// list ([`Self::rows`]), not copied.
#[derive(Debug, Clone, Default)]
pub struct HostSessions {
    hosts: BTreeMap<String, BTreeMap<String, Arc<SessionInfo>>>,
    /// Hosts whose stream is down, with why.
    pub errors: BTreeMap<String, String>,
}

impl HostSessions {
    /// Applies an event of `host`; returns whether the rows changed.
    pub fn apply(&mut self, host: &str, event: HostEvent) -> bool {
        match event {
            HostEvent::Snapshot(rows) => {
                self.errors.remove(host);
                let first = !self.hosts.contains_key(host);
                let old = self.hosts.remove(host).unwrap_or_default();
                let mut changed = first;
                // Unchanged rows keep their shared copy.
                let new: BTreeMap<String, Arc<SessionInfo>> = rows
                    .into_iter()
                    .map(|s| {
                        let row = match old.get(&s.id) {
                            Some(o) if **o == s => o.clone(),
                            _ => {
                                changed = true;
                                Arc::new(s)
                            }
                        };
                        (row.id.clone(), row)
                    })
                    .collect();
                changed |= new.len() != old.len();
                self.hosts.insert(host.to_owned(), new);
                changed
            }
            HostEvent::Changed(s) => {
                let rows = self.hosts.entry(host.to_owned()).or_default();
                if rows.get(&s.id).is_some_and(|o| **o == *s) {
                    return false;
                }
                rows.insert(s.id.clone(), Arc::new(*s));
                true
            }
            HostEvent::Removed(id) => self
                .hosts
                .get_mut(host)
                .is_some_and(|r| r.remove(&id).is_some()),
            HostEvent::Disconnected(why) => {
                self.errors.insert(host.to_owned(), why);
                false
            }
            HostEvent::Hello => false,
        }
    }

    /// Forgets `host` (it left the host set); returns whether rows went.
    pub fn remove_host(&mut self, host: &str) -> bool {
        self.errors.remove(host);
        self.hosts.remove(host).is_some_and(|r| !r.is_empty())
    }

    /// All rows (any order; the sidebar sorts them), shared.
    pub fn rows(&self) -> Vec<Arc<SessionInfo>> {
        self.hosts
            .values()
            .flat_map(|r| r.values().cloned())
            .collect()
    }

    /// Whether `host` has reported: its snapshot arrived, or its stream
    /// failed.
    pub fn reported(&self, host: &str) -> bool {
        self.hosts.contains_key(host) || self.errors.contains_key(host)
    }
}

/// Follows `host`'s `babysit events` until the receiver goes away,
/// reconnecting after a pause whenever the stream ends (backing off while
/// it ends before `hello`). When a stream ends before `hello` and `babysit
/// list` works on the host, the host has no `events`: its list is polled
/// every [`LIST_POLL_INTERVAL`] from then on.
pub async fn watch_host<T: Transport>(
    transport: &T,
    host: String,
    events: UnboundedSender<(String, HostEvent)>,
) {
    let send = |e: HostEvent| events.unbounded_send((host.clone(), e)).is_ok();
    let mut delay = RETRY;
    loop {
        let mut hello = false;
        let why = match transport.events(&host) {
            Err(e) => format!("{e:#}"),
            Ok(mut stream) => {
                let mut framer = Framer::new(0);
                let mut buf = vec![0u8; 64 * 1024];
                loop {
                    match stream.reader.read(&mut buf).await {
                        Ok(0) => break "event stream ended".to_owned(),
                        Err(e) => break format!("event stream failed: {e}"),
                        Ok(n) => {
                            for frame in framer.push(&buf[..n]) {
                                match parse_event(&host, &frame.bytes) {
                                    Some(HostEvent::Hello) => hello = true,
                                    Some(e) => {
                                        if !send(e) {
                                            return;
                                        }
                                    }
                                    None => {}
                                }
                            }
                        }
                    }
                }
            }
        };
        if hello {
            delay = RETRY;
        } else {
            // No `hello`: the host has no events, or it is down.
            match transport.list(&host).await {
                Ok(rows) => {
                    if send(HostEvent::Snapshot(rows)) {
                        poll_host(transport, &host, &send).await;
                    }
                    return;
                }
                Err(e) => {
                    let why = format!("{why}; list failed: {e:#}");
                    if !send(HostEvent::Disconnected(why)) {
                        return;
                    }
                    async_io::Timer::after(delay).await;
                    delay = (delay * 2).min(MAX_RETRY);
                    continue;
                }
            }
        }
        if !send(HostEvent::Disconnected(why)) {
            return;
        }
        async_io::Timer::after(delay).await;
    }
}

/// Polls `babysit list` of `host` until the receiver goes away, backing off
/// while it fails.
async fn poll_host<T: Transport>(transport: &T, host: &str, send: &impl Fn(HostEvent) -> bool) {
    let mut delay = LIST_POLL_INTERVAL;
    loop {
        async_io::Timer::after(delay).await;
        let event = match transport.list(host).await {
            Ok(rows) => {
                delay = LIST_POLL_INTERVAL;
                HostEvent::Snapshot(rows)
            }
            Err(e) => {
                delay = (delay * 2).min(MAX_RETRY);
                HostEvent::Disconnected(format!("list failed: {e:#}"))
            }
        };
        if !send(event) {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_kinds_and_edit_diffs() {
        use crate::pi::reducer::{edit_diff, tool_kind};
        assert_eq!(tool_kind("bash"), "shell");
        assert_eq!(tool_kind("edit"), "file");
        assert_eq!(tool_kind("ls"), "file");
        // Only pi's built-in tools have a kind.
        assert_eq!(tool_kind("my_tool"), "other");
        assert_eq!(tool_kind("run_agent"), "other");
        assert_eq!(tool_kind("web_search"), "other");
        let args = serde_json::json!({"path": "a", "edits": [
            {"oldText": "x\ny", "newText": "z"},
            {"oldText": "p", "newText": "q"}
        ]});
        assert_eq!(edit_diff(&args), "- x\n- y\n+ z\n\n- p\n+ q");
        assert_eq!(edit_diff(&serde_json::json!({"command": "ls"})), "");
    }

    #[test]
    fn events_keep_a_host_current() {
        let mut s = HostSessions::default();
        let snap = br#"{"type":"snapshot","sessions":[{"id":"a","state":"running"},{"id":"b","state":"exited"}]}"#;
        let e = parse_event("ts://h", snap).unwrap();
        assert!(s.apply("ts://h", e.clone()));
        assert!(!s.apply("ts://h", e), "same snapshot changes nothing");
        assert_eq!(s.rows().len(), 2);
        assert!(s.rows().iter().all(|r| r.host == "ts://h"));

        let changed = br#"{"type":"changed","session":{"id":"a","state":"exited"}}"#;
        assert!(s.apply("ts://h", parse_event("ts://h", changed).unwrap()));
        let a = s.rows().into_iter().find(|r| r.id == "a").unwrap();
        assert_eq!(a.state, "exited");

        let removed = br#"{"type":"removed","id":"b"}"#;
        assert!(s.apply("ts://h", parse_event("ts://h", removed).unwrap()));
        assert_eq!(s.rows().len(), 1);

        assert_eq!(
            parse_event("ts://h", br#"{"type":"hello","protocol":1}"#),
            Some(HostEvent::Hello)
        );
        assert_eq!(parse_event("ts://h", br#"{"type":"synced"}"#), None);
        assert!(!s.apply("ts://h", HostEvent::Disconnected("down".into())));
        assert_eq!(s.rows().len(), 1, "rows are kept while disconnected");
        assert_eq!(s.errors["ts://h"], "down");

        // A host that left the host set takes its rows and error along.
        assert!(s.remove_host("ts://h"));
        assert!(s.rows().is_empty());
        assert!(s.errors.is_empty());
        assert!(!s.remove_host("ts://h"));
    }
}
