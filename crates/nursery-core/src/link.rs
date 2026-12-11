//! `babysit://` URLs, which babysit's pi extension puts on its widget rows.
//!
//! `babysit://open?host=<host>&session=<id>` names one babysit session; both
//! values are percent-encoded (`ts://` hosts contain `://`). `host` is
//! `local`, an SSH destination or `ts://<name>`, and defaults to `local`.
//! Other query parameters are ignored.

use std::fmt;

use url::Url;

use crate::transport::SessionRef;

/// The URL scheme nursery registers for.
pub const SCHEME: &str = "babysit";

/// What a `babysit://` URL asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Link {
    /// Open the session in the window.
    Open(SessionRef),
}

/// Why a URL is not a usable `babysit://` link.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinkError {
    Malformed(String),
    Scheme(String),
    UnknownAction(String),
    MissingSession,
    Empty(&'static str),
    Repeated(&'static str),
}

impl fmt::Display for LinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Malformed(e) => write!(f, "malformed URL: {e}"),
            Self::Scheme(s) => write!(f, "not a {SCHEME}:// URL (scheme {s:?})"),
            Self::UnknownAction(a) => write!(f, "unknown action {a:?}"),
            Self::MissingSession => write!(f, "no session parameter"),
            Self::Empty(p) => write!(f, "empty {p} parameter"),
            Self::Repeated(p) => write!(f, "repeated {p} parameter"),
        }
    }
}

impl std::error::Error for LinkError {}

/// Parses a `babysit://` URL.
pub fn parse(url: &str) -> Result<Link, LinkError> {
    let url = Url::parse(url).map_err(|e| LinkError::Malformed(e.to_string()))?;
    if url.scheme() != SCHEME {
        return Err(LinkError::Scheme(url.scheme().to_owned()));
    }
    let action = url.host_str().unwrap_or_default();
    if action != "open" || !matches!(url.path(), "" | "/") {
        return Err(LinkError::UnknownAction(format!("{action}{}", url.path())));
    }
    let mut host = None;
    let mut session = None;
    for (key, value) in url.query_pairs() {
        let (slot, name) = match key.as_ref() {
            "host" => (&mut host, "host"),
            "session" => (&mut session, "session"),
            _ => continue,
        };
        if slot.is_some() {
            return Err(LinkError::Repeated(name));
        }
        if value.is_empty() {
            return Err(LinkError::Empty(name));
        }
        *slot = Some(value.into_owned());
    }
    let session = session.ok_or(LinkError::MissingSession)?;
    let host = host.unwrap_or_else(|| "local".to_owned());
    Ok(Link::Open(SessionRef::new(host, session)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open(host: &str, id: &str) -> Result<Link, LinkError> {
        Ok(Link::Open(SessionRef::new(host, id)))
    }

    #[test]
    fn local_session() {
        assert_eq!(
            parse("babysit://open?host=local&session=job-0"),
            open("local", "job-0")
        );
    }

    #[test]
    fn percent_encoded_values() {
        // As encodeURIComponent writes them.
        assert_eq!(
            parse("babysit://open?host=ts%3A%2F%2Fbox&session=a%2Fb%20c%2Bd%26e"),
            open("ts://box", "a/b c+d&e")
        );
        assert_eq!(
            parse("babysit://open?host=me%40build.example&session=x"),
            open("me@build.example", "x")
        );
        assert_eq!(
            parse("babysit://open?session=%E3%81%82"),
            open("local", "あ")
        );
        // Form encoding: `+` is a space.
        assert_eq!(parse("babysit://open?session=a+b"), open("local", "a b"));
    }

    #[test]
    fn parameter_order_trailing_slash_and_extra_parameters() {
        assert_eq!(
            parse("babysit://open/?session=s&from=pi&host=ts%3A%2F%2Fbox"),
            open("ts://box", "s")
        );
    }

    #[test]
    fn host_defaults_to_local() {
        assert_eq!(parse("babysit://open?session=s"), open("local", "s"));
    }

    #[test]
    fn missing_or_bad_parameters() {
        assert_eq!(
            parse("babysit://open?host=local"),
            Err(LinkError::MissingSession)
        );
        assert_eq!(parse("babysit://open"), Err(LinkError::MissingSession));
        assert_eq!(
            parse("babysit://open?session="),
            Err(LinkError::Empty("session"))
        );
        assert_eq!(
            parse("babysit://open?host=&session=s"),
            Err(LinkError::Empty("host"))
        );
        assert_eq!(
            parse("babysit://open?session=a&session=b"),
            Err(LinkError::Repeated("session"))
        );
    }

    #[test]
    fn other_urls() {
        assert_eq!(
            parse("babysit://close?session=s"),
            Err(LinkError::UnknownAction("close".into()))
        );
        assert_eq!(
            parse("babysit://open/extra?session=s"),
            Err(LinkError::UnknownAction("open/extra".into()))
        );
        assert_eq!(
            parse("nursery://open?session=s"),
            Err(LinkError::Scheme("nursery".into()))
        );
        assert!(matches!(parse("not a url"), Err(LinkError::Malformed(_))));
    }
}
