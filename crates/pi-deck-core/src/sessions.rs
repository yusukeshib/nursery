//! The session list across hosts and new-session specs (plan decisions 7, 8).
//!
//! Pure: the app polls [`crate::transport::Transport::list`] and turns the
//! rows into the `$.sessions` data model with [`session_rows`].

use serde_json::{Value, json};

use crate::transport::{RunSpec, SessionInfo, SessionRef};

/// babysit namespace of pi RPC sessions.
pub const NAMESPACE: &str = "pi-rpc";

/// How often the app polls the session list.
pub const POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

/// The command a new session runs.
pub fn pi_command() -> Vec<String> {
    vec!["pi".into(), "--mode".into(), "rpc".into()]
}

/// `babysit --host HOST run -d --no-tty --namespace pi-rpc --json [--cwd DIR] -- pi --mode rpc`.
/// An empty (or all-whitespace) `cwd` means the host's default directory.
pub fn new_session_spec(host: &str, cwd: Option<&str>) -> RunSpec {
    RunSpec {
        host: host.to_owned(),
        namespace: NAMESPACE.to_owned(),
        cwd: cwd
            .map(str::trim)
            .filter(|c| !c.is_empty())
            .map(str::to_owned),
        command: pi_command(),
    }
}

/// `2026-12-10T19:08:16.078Z` → `2026-12-10 19:08` (UTC, as babysit prints it).
pub fn short_time(rfc3339: &str) -> String {
    match rfc3339.get(..16) {
        Some(s) if s.as_bytes().get(10) == Some(&b'T') => s.replacen('T', " ", 1),
        _ => rfc3339.to_owned(),
    }
}

/// The `$.sessions` rows, newest first. `selected` marks the open session.
///
/// Each row: `key` (`host/id`), `kind` (`session`, for template matching),
/// `host`, `id`, `cwd`, `state`, `running`, `exit_code`, `started_at`,
/// `started` (short form), `selected` and `raw` (the babysit row).
pub fn session_rows(list: &[SessionInfo], selected: Option<&SessionRef>) -> Vec<Value> {
    let mut rows: Vec<&SessionInfo> = list.iter().collect();
    // RFC 3339 UTC timestamps sort as strings; rows without one go last.
    rows.sort_by(|a, b| {
        b.started_at
            .cmp(&a.started_at)
            .then_with(|| a.host.cmp(&b.host))
            .then_with(|| a.id.cmp(&b.id))
    });
    rows.into_iter()
        .map(|s| {
            let is_selected = selected.is_some_and(|r| r.host == s.host && r.id == s.id);
            json!({
                "key": format!("{}/{}", s.host, s.id),
                "kind": "session",
                "host": s.host,
                "id": s.id,
                "cwd": s.cwd,
                "state": s.state,
                "running": s.is_running(),
                "exit_code": s.exit_code,
                "started_at": s.started_at,
                "started": s.started_at.as_deref().map(short_time),
                "selected": is_selected,
                "raw": s.raw,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::parse_list;

    #[test]
    fn rows_are_sorted_and_marked() {
        let list = parse_list(
            br#"[
            {"id":"old","host":"ts://a","state":"killed","started_at":"2026-12-10T18:00:00Z","alive":false,"exit_code":129},
            {"id":"new","host":"local","state":"running","started_at":"2026-12-10T19:00:00.5Z","alive":true},
            {"id":"nostamp","host":"ts://b","state":"exited"}
        ]"#,
        )
        .unwrap();
        let sel = SessionRef::new("ts://a", "old");
        let rows = session_rows(&list, Some(&sel));
        let ids: Vec<&str> = rows.iter().map(|r| r["id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["new", "old", "nostamp"]);
        assert_eq!(rows[0]["key"], "local/new");
        assert_eq!(rows[0]["kind"], "session");
        assert_eq!(rows[0]["running"], true);
        assert_eq!(rows[0]["selected"], false);
        assert_eq!(rows[0]["started"], "2026-12-10 19:00");
        assert_eq!(rows[1]["selected"], true);
        assert_eq!(rows[1]["state"], "killed");
        assert_eq!(rows[1]["exit_code"], 129);
        assert_eq!(rows[1]["raw"]["alive"], false);
        assert_eq!(rows[2]["started"], Value::Null);
        assert_eq!(rows[2]["cwd"], Value::Null);
    }

    #[test]
    fn new_session_spec_runs_pi_in_rpc_mode() {
        let s = new_session_spec("ts://h", Some("  /work  "));
        assert_eq!(s.host, "ts://h");
        assert_eq!(s.namespace, "pi-rpc");
        assert_eq!(s.cwd.as_deref(), Some("/work"));
        assert_eq!(s.command, ["pi", "--mode", "rpc"]);
        assert_eq!(new_session_spec("local", Some(" ")).cwd, None);
        assert_eq!(new_session_spec("local", None).cwd, None);
    }
}
