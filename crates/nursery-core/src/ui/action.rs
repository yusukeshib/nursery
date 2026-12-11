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
    /// Ask where to start a new session on `host` (opens the sheet).
    BeginNewSession(String),
    /// Close the new-session sheet.
    CancelNewSession,
    StopSession(SessionRef),
    /// Drop a Stop waiting for its confirmation.
    CancelStop,
    /// Ask for a new title of a session (opens the rename sheet).
    BeginRename(SessionRef),
    /// Close the rename sheet.
    CancelRename,
    /// Set the session's title; an empty title removes it.
    RenameSession {
        session: SessionRef,
        title: String,
    },
    /// Open or close the sidebar section of a host.
    ToggleHost(String),
    /// Set (or, with its current color, clear) a session's color tag.
    SetTag {
        session: SessionRef,
        color: String,
    },
    /// Set filter `field` to `value` (see [`crate::filter::Filter::set`]).
    SetFilter {
        field: String,
        value: String,
    },
    /// Toggle filter `field` (or `value` in it).
    ToggleFilter {
        field: String,
        value: Option<String>,
    },
    ResetFilter,
    /// Switch the open session's view (transcript, log, screen).
    SetView(String),
    /// Install the verified update and restart.
    ApplyUpdate,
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
        "set_filter" | "toggle_filter" => {
            let field = call
                .and_then(|c| text(&c.field, scope))
                .ok_or_else(|| format!("{}: no `field`", spec.name()))?;
            // The value is not trimmed: a query may end in a space while
            // the user types.
            let value = call
                .and_then(|c| c.value.as_deref())
                .map(|t| path::interpolate(t, scope));
            if spec.name() == "set_filter" {
                Ok(Action::SetFilter {
                    field,
                    value: value.unwrap_or_default(),
                })
            } else {
                Ok(Action::ToggleFilter {
                    field,
                    value: value.filter(|v| !v.trim().is_empty()),
                })
            }
        }
        "reset_filter" => Ok(Action::ResetFilter),
        "cancel_stop" => Ok(Action::CancelStop),
        "begin_new_session" => call
            .and_then(|c| text(&c.host, scope))
            .or_else(|| current.map(|s| s.host.clone()))
            .or_else(|| Some("local".to_owned()))
            .map(Action::BeginNewSession)
            .ok_or_else(|| "begin_new_session: no host".to_owned()),
        "cancel_new_session" => Ok(Action::CancelNewSession),
        "begin_rename" => target(spec, scope)
            .or_else(|| current.cloned())
            .map(Action::BeginRename)
            .ok_or_else(|| "begin_rename: no session is open".into()),
        "cancel_rename" => Ok(Action::CancelRename),
        "apply_update" => Ok(Action::ApplyUpdate),
        "rename_session" => {
            let session = target(spec, scope)
                .or_else(|| current.cloned())
                .ok_or_else(|| "rename_session: no session".to_owned())?;
            Ok(Action::RenameSession {
                session,
                title: call.and_then(|c| text(&c.value, scope)).unwrap_or_default(),
            })
        }
        "toggle_host" => call
            .and_then(|c| text(&c.value, scope))
            .or_else(|| {
                scope
                    .item
                    .and_then(|i| i.get("host"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .map(Action::ToggleHost)
            .ok_or_else(|| "toggle_host: no host (needs `value` or a host item)".to_owned()),
        "set_tag" => {
            let session = target(spec, scope)
                .or_else(|| current.cloned())
                .ok_or_else(|| "set_tag: no session".to_owned())?;
            let color = call
                .and_then(|c| text(&c.value, scope))
                .ok_or_else(|| "set_tag: no `value` (a color)".to_owned())?;
            Ok(Action::SetTag { session, color })
        }
        "set_view" => call
            .and_then(|c| text(&c.value, scope))
            .map(Action::SetView)
            .ok_or_else(|| "set_view: no `value` (transcript, log, screen)".to_owned()),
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
    fn filter_and_view_actions() {
        let data = json!({"input": {"q": "abc ", "h": "ts://a"}});
        let scope = Scope::new(&data);
        let item = json!({"kind": "x", "k": "deck"});
        assert_eq!(
            resolve(
                &spec(json!({"name": "set_filter", "field": "query", "value": "{{ $.input.q }}"})),
                scope,
                None
            ),
            Ok(Action::SetFilter {
                field: "query".into(),
                value: "abc ".into()
            })
        );
        assert_eq!(
            resolve(
                &spec(json!({"name": "toggle_filter", "field": "kinds", "value": "{{ item.k }}"})),
                scope.with_item(&item),
                None
            ),
            Ok(Action::ToggleFilter {
                field: "kinds".into(),
                value: Some("deck".into())
            })
        );
        assert_eq!(
            resolve(
                &spec(json!({"name": "toggle_filter", "field": "running_only"})),
                scope,
                None
            ),
            Ok(Action::ToggleFilter {
                field: "running_only".into(),
                value: None
            })
        );
        assert!(
            resolve(
                &spec(json!({"name": "set_filter", "value": "x"})),
                scope,
                None
            )
            .is_err()
        );
        assert_eq!(
            resolve(&spec(json!("reset_filter")), scope, None),
            Ok(Action::ResetFilter)
        );
        assert_eq!(
            resolve(
                &spec(json!({"name": "set_view", "value": "screen"})),
                scope,
                None
            ),
            Ok(Action::SetView("screen".into()))
        );
        assert!(resolve(&spec(json!("set_view")), scope, None).is_err());
    }

    #[test]
    fn set_tag_names_the_item_or_the_open_session() {
        let data = json!({});
        let scope = Scope::new(&data);
        let item = json!({"kind": "session", "host": "ts://h", "id": "s"});
        let current = SessionRef::new("local", "cur");
        let red = spec(json!({"name": "set_tag", "value": "red"}));
        assert_eq!(
            resolve(&red, scope.with_item(&item), Some(&current)),
            Ok(Action::SetTag {
                session: SessionRef::new("ts://h", "s"),
                color: "red".into()
            })
        );
        assert_eq!(
            resolve(&red, scope, Some(&current)),
            Ok(Action::SetTag {
                session: current.clone(),
                color: "red".into()
            })
        );
        assert!(resolve(&spec(json!("set_tag")), scope, Some(&current)).is_err());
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
