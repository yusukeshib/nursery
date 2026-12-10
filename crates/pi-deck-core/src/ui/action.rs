//! Resolving a definition's action against the data model: what to do, with
//! every binding evaluated. Pure; the app executes the result.

use serde_json::Value;

use super::model::ActionSpec;
use super::path::{self, Scope};
use crate::transport::SessionRef;

/// A resolved action.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    /// Send the text of textarea `input` (the action's `input`, or the
    /// textarea that submitted it).
    SendPrompt {
        input: Option<String>,
    },
    Abort,
    /// A pi RPC command, interpolated.
    SendRpc(Value),
    OpenSession(SessionRef),
    NewSession {
        host: String,
        cwd: Option<String>,
    },
    StopSession(SessionRef),
}

fn text(template: &Option<String>, scope: Scope<'_>) -> Option<String> {
    template
        .as_deref()
        .map(|t| path::interpolate(t, scope).trim().to_owned())
        .filter(|s| !s.is_empty())
}

/// The session an action names: its `host` / `session` arguments, else the
/// template item's `host` / `id`.
fn target(spec: &ActionSpec, scope: Scope<'_>) -> Option<SessionRef> {
    if let Some(call) = spec.call()
        && let Some(id) = text(&call.session, scope)
    {
        let host = text(&call.host, scope).unwrap_or_else(|| "local".to_owned());
        return Some(SessionRef::new(host, id));
    }
    let item = scope.item?;
    let id = item.get("id").and_then(Value::as_str)?;
    let host = item.get("host").and_then(Value::as_str).unwrap_or("local");
    Some(SessionRef::new(host, id))
}

/// Resolves `spec` in `scope` (with `item` when it runs inside a template).
/// `current` is the open session. Errors are messages for the user.
pub fn resolve(
    spec: &ActionSpec,
    scope: Scope<'_>,
    current: Option<&SessionRef>,
) -> Result<Action, String> {
    let call = spec.call();
    match spec.name() {
        "send_prompt" => Ok(Action::SendPrompt {
            input: spec.input().map(str::to_owned),
        }),
        "abort" => Ok(Action::Abort),
        "send_rpc" => spec
            .rpc()
            .map(|rpc| Action::SendRpc(path::interpolate_value(rpc, scope)))
            .ok_or_else(|| "send_rpc: no `rpc` command".to_owned()),
        "open_session" => target(spec, scope)
            .map(Action::OpenSession)
            .ok_or_else(|| "open_session: no session (needs `session` or a session item)".into()),
        "stop_session" => target(spec, scope)
            .or_else(|| current.cloned())
            .map(Action::StopSession)
            .ok_or_else(|| "stop_session: no session is open".into()),
        "new_session" => {
            let host = call
                .and_then(|c| text(&c.host, scope))
                .ok_or_else(|| "new_session: choose a host".to_owned())?;
            Ok(Action::NewSession {
                host,
                cwd: call.and_then(|c| text(&c.cwd, scope)),
            })
        }
        other => Err(format!("unknown action `{other}`")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn spec(v: Value) -> ActionSpec {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn session_actions_use_arguments_item_or_current() {
        let data =
            json!({"input": {"new-host": "ts://h2", "new-cwd": "  /srv/app\n", "empty": ""}});
        let item = json!({"kind": "session", "host": "ts://h1", "id": "abc"});
        let scope = Scope::new(&data);
        let in_item = scope.with_item(&item);
        let current = SessionRef::new("local", "cur");

        assert_eq!(
            resolve(&spec(json!("open_session")), in_item, None),
            Ok(Action::OpenSession(SessionRef::new("ts://h1", "abc")))
        );
        assert!(resolve(&spec(json!("open_session")), scope, Some(&current)).is_err());
        assert_eq!(
            resolve(
                &spec(json!({"name": "open_session", "session": "x1"})),
                in_item,
                None
            ),
            Ok(Action::OpenSession(SessionRef::new("local", "x1")))
        );
        assert_eq!(
            resolve(&spec(json!("stop_session")), in_item, Some(&current)),
            Ok(Action::StopSession(SessionRef::new("ts://h1", "abc")))
        );
        assert_eq!(
            resolve(&spec(json!("stop_session")), scope, Some(&current)),
            Ok(Action::StopSession(current.clone()))
        );
        assert!(resolve(&spec(json!("stop_session")), scope, None).is_err());

        let new = spec(json!({"name": "new_session",
            "host": "{{ $.input.new-host }}", "cwd": "{{ $.input.new-cwd }}"}));
        assert_eq!(
            resolve(&new, scope, None),
            Ok(Action::NewSession {
                host: "ts://h2".into(),
                cwd: Some("/srv/app".into())
            })
        );
        let no_host = spec(json!({"name": "new_session", "host": "{{ $.input.empty }}"}));
        assert!(resolve(&no_host, scope, None).is_err());
        let no_cwd =
            spec(json!({"name": "new_session", "host": "local", "cwd": "{{ $.input.empty }}"}));
        assert_eq!(
            resolve(&no_cwd, scope, None),
            Ok(Action::NewSession {
                host: "local".into(),
                cwd: None
            })
        );
    }

    #[test]
    fn prompt_abort_and_rpc() {
        let data = json!({"session": {"id": "s"}});
        let scope = Scope::new(&data);
        assert_eq!(
            resolve(&spec(json!("send_prompt")), scope, None),
            Ok(Action::SendPrompt { input: None })
        );
        assert_eq!(
            resolve(&spec(json!("abort")), scope, None),
            Ok(Action::Abort)
        );
        assert_eq!(
            resolve(
                &spec(json!({"name": "send_rpc", "rpc": {"type": "x", "s": "{{ $.session.id }}"}})),
                scope,
                None
            ),
            Ok(Action::SendRpc(json!({"type": "x", "s": "s"})))
        );
        assert!(resolve(&spec(json!("teleport")), scope, None).is_err());
    }
}
