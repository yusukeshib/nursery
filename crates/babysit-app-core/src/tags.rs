//! Color tags of sessions, like Finder's, but one color per session.
//!
//! The app keeps them itself (babysit knows nothing of them): in
//! [`crate::filter::SavedState`] (`~/.config/babysit-app/state.json`), keyed by
//! `host/id`. Entries of sessions that have not been listed for
//! [`PRUNE_AFTER`] are dropped, but only while their host's list is read
//! fine: a host that cannot be reached (or has not reported yet) keeps its
//! sessions' colors.

use std::collections::{BTreeMap, HashSet};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use schemars::JsonSchema;
use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

/// The tag colors, in Finder's order. Read as [`TagColor::parse`] reads
/// them (any case, `grey` is gray); written in lowercase.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TagColor {
    Red,
    Orange,
    Yellow,
    Green,
    Blue,
    Purple,
    Gray,
}

impl TagColor {
    pub const ALL: [TagColor; 7] = [
        TagColor::Red,
        TagColor::Orange,
        TagColor::Yellow,
        TagColor::Green,
        TagColor::Blue,
        TagColor::Purple,
        TagColor::Gray,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            TagColor::Red => "red",
            TagColor::Orange => "orange",
            TagColor::Yellow => "yellow",
            TagColor::Green => "green",
            TagColor::Blue => "blue",
            TagColor::Purple => "purple",
            TagColor::Gray => "gray",
        }
    }

    /// The color's name as Finder's menu shows it.
    pub fn label(self) -> &'static str {
        match self {
            TagColor::Red => "Red",
            TagColor::Orange => "Orange",
            TagColor::Yellow => "Yellow",
            TagColor::Green => "Green",
            TagColor::Blue => "Blue",
            TagColor::Purple => "Purple",
            TagColor::Gray => "Gray",
        }
    }

    /// `red`, … (case-insensitive; `grey` is `gray`).
    pub fn parse(s: &str) -> Option<Self> {
        let s = s.trim().to_ascii_lowercase();
        if s == "grey" {
            return Some(TagColor::Gray);
        }
        Self::ALL.into_iter().find(|c| c.as_str() == s)
    }

    /// The color names, comma-separated (for messages).
    pub fn names() -> String {
        Self::ALL.map(TagColor::as_str).join(", ")
    }
}

impl<'de> Deserialize<'de> for TagColor {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        TagColor::parse(&s).ok_or_else(|| {
            D::Error::custom(format!(
                "unknown tag color `{s}` (expected {})",
                TagColor::names()
            ))
        })
    }
}

/// How long the color of a session stays after it was last listed.
pub const PRUNE_AFTER: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// `seen` is written at most this often per session (it is only for
/// pruning).
const SEEN_STEP: u64 = 60 * 60;

/// One session's color.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagEntry {
    pub color: TagColor,
    /// When the session was last listed (Unix seconds).
    #[serde(default)]
    pub seen: u64,
}

/// Every session's color, by `host/id`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Tags(BTreeMap<String, TagEntry>);

/// The key of a session in [`Tags`].
pub fn key(host: &str, id: &str) -> String {
    format!("{host}/{id}")
}

/// Now, in Unix seconds.
pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

impl Tags {
    /// Reads a state file's `tags` entry by entry: an entry this version of the app
    /// cannot read (a color of a newer one) loses only itself; why is
    /// added to `dropped`.
    pub fn from_value_lenient(value: &Value, dropped: &mut Vec<String>) -> Self {
        let Some(entries) = value.as_object() else {
            dropped.push("tags: not an object".to_owned());
            return Self::default();
        };
        let mut tags = BTreeMap::new();
        for (k, v) in entries {
            match serde_json::from_value::<TagEntry>(v.clone()) {
                Ok(e) => {
                    tags.insert(k.clone(), e);
                }
                Err(e) => dropped.push(format!("the tag of {k}: {e}")),
            }
        }
        Self(tags)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The color of `host/id`, if it has one.
    pub fn get(&self, host: &str, id: &str) -> Option<TagColor> {
        self.0.get(&key(host, id)).map(|e| e.color)
    }

    /// Sets the session's color to `color`, replacing another one; its
    /// current color clears it (as clicking a checked dot does). `now`:
    /// Unix seconds (the session is listed when it is tagged).
    pub fn set(&mut self, host: &str, id: &str, color: TagColor, now: u64) {
        let k = key(host, id);
        if self.0.get(&k).is_some_and(|e| e.color == color) {
            self.0.remove(&k);
        } else {
            self.0.insert(k, TagEntry { color, seen: now });
        }
    }

    /// Notes the sessions listed now (`listed`: their keys) and drops the
    /// entries of sessions not listed for [`PRUNE_AFTER`] whose host is in
    /// `healthy` (its list was read without an error). Returns whether
    /// anything changed (to save).
    pub fn refresh(
        &mut self,
        listed: &HashSet<String>,
        healthy: &HashSet<String>,
        now: u64,
    ) -> bool {
        let mut changed = false;
        let limit = PRUNE_AFTER.as_secs();
        self.0.retain(|k, e| {
            if listed.contains(k) {
                if now.saturating_sub(e.seen) >= SEEN_STEP {
                    e.seen = now;
                    changed = true;
                }
                return true;
            }
            let host = k.rsplit_once('/').map_or("", |(h, _)| h);
            let keep = !healthy.contains(host) || now.saturating_sub(e.seen) < limit;
            changed |= !keep;
            keep
        });
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(keys: &[&str]) -> HashSet<String> {
        keys.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn one_color_replaced_or_cleared() {
        let mut t = Tags::default();
        t.set("local", "a", TagColor::Blue, 10);
        assert_eq!(t.get("local", "a"), Some(TagColor::Blue));
        t.set("local", "a", TagColor::Red, 10);
        assert_eq!(t.get("local", "a"), Some(TagColor::Red), "replaced");
        t.set("local", "a", TagColor::Red, 10);
        assert_eq!(t.get("local", "a"), None, "its own color clears it");
        assert!(t.is_empty());
    }

    #[test]
    fn parse_names() {
        assert_eq!(TagColor::parse(" Red "), Some(TagColor::Red));
        assert_eq!(TagColor::parse("grey"), Some(TagColor::Gray));
        assert_eq!(TagColor::parse("pink"), None);
        for c in TagColor::ALL {
            assert_eq!(TagColor::parse(c.as_str()), Some(c));
        }
    }

    #[test]
    fn refresh_prunes_only_long_unlisted_sessions_of_healthy_hosts() {
        let day = 24 * 60 * 60;
        let mut t = Tags::default();
        t.set("local", "listed", TagColor::Red, 0);
        t.set("local", "gone", TagColor::Red, 0);
        t.set("local", "recent", TagColor::Red, 6 * day);
        t.set("ts://down", "x", TagColor::Green, 0);
        let now = 8 * day;
        let changed = t.refresh(&set(&["local/listed"]), &set(&["local"]), now);
        assert!(changed);
        assert_eq!(t.get("local", "listed"), Some(TagColor::Red));
        assert_eq!(t.get("local", "gone"), None, "pruned");
        assert_eq!(
            t.get("local", "recent"),
            Some(TagColor::Red),
            "not long enough"
        );
        assert_eq!(
            t.get("ts://down", "x"),
            Some(TagColor::Green),
            "its host's list failed (or has not reported): kept"
        );
        // `seen` advanced for the listed one: no change within the step.
        assert!(!t.refresh(&set(&["local/listed"]), &set(&["local"]), now + 10));
    }

    #[test]
    fn json_round_trip() {
        let mut t = Tags::default();
        t.set("ts://h", "s1", TagColor::Purple, 5);
        let text = serde_json::to_string(&t).unwrap();
        assert_eq!(text, r#"{"ts://h/s1":{"color":"purple","seen":5}}"#);
        assert_eq!(serde_json::from_str::<Tags>(&text).unwrap(), t);
    }

    #[test]
    fn unreadable_entries_lose_only_themselves() {
        let v = serde_json::json!({
            "local/a": {"color": "red", "seen": 1},
            "local/b": {"color": "teal", "seen": 2},
            "local/c": {"color": "gray"},
        });
        let mut dropped = Vec::new();
        let t = Tags::from_value_lenient(&v, &mut dropped);
        assert_eq!(t.get("local", "a"), Some(TagColor::Red));
        assert_eq!(t.get("local", "b"), None);
        assert_eq!(t.get("local", "c"), Some(TagColor::Gray));
        assert_eq!(dropped.len(), 1, "{dropped:?}");
        assert!(dropped[0].contains("local/b"), "{dropped:?}");
    }
}
