//! The window's history of sessions shown, as a browser's: every session
//! the window shows is a visit; Back and Forward move through the visits
//! without adding any, and a visit after Back drops the ones ahead.
//! Sessions no longer listed are skipped and dropped. In memory only.

use babysit_app_core::transport::SessionRef;

/// How many visits are kept; the oldest go first.
pub const CAP: usize = 100;

#[derive(Debug, Clone, Default)]
pub struct History {
    entries: Vec<SessionRef>,
    /// The current entry (shown, or being opened by Back or Forward);
    /// meaningless while `entries` is empty.
    index: usize,
    /// The sessions Back and Forward asked to open that the window has
    /// not shown yet, oldest first: showing them is not a visit.
    opening: Vec<SessionRef>,
}

/// A step through the history.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Back,
    Forward,
}

impl History {
    /// The window shows `session` now: a visit, unless Back or Forward
    /// opened it or it is the current entry.
    pub fn shown(&mut self, session: &SessionRef) {
        if let Some(i) = self.opening.iter().position(|s| s == session) {
            self.opening.drain(..=i);
            return;
        }
        self.opening.clear();
        if self.entries.get(self.index) == Some(session) {
            return;
        }
        self.entries.truncate(self.index + 1);
        self.entries.push(session.clone());
        if self.entries.len() > CAP {
            let over = self.entries.len() - CAP;
            self.entries.drain(..over);
        }
        self.index = self.entries.len() - 1;
    }

    /// Moves one entry back or forward, past (and dropping) sessions that
    /// are not `listed`. Returns the session to open: the entry moved to,
    /// unless the window will show it anyway: it is the session opened by
    /// the last step still in flight, or the one `shown` now when none is.
    /// (Back, then Forward before the window showed the first, has to open
    /// the session shown again: the first step's session opens otherwise.)
    /// `None` without one.
    pub fn go(
        &mut self,
        step: Step,
        shown: Option<&SessionRef>,
        listed: impl Fn(&SessionRef) -> bool,
    ) -> Option<SessionRef> {
        self.prune(listed);
        let index = match step {
            Step::Back => self.index.checked_sub(1)?,
            Step::Forward => Some(self.index + 1).filter(|i| *i < self.entries.len())?,
        };
        self.index = index;
        let target = self.entries[index].clone();
        if self.opening.last().or(shown) == Some(&target) {
            return None;
        }
        self.opening.push(target.clone());
        Some(target)
    }

    /// Whether [`Self::go`] would move.
    pub fn can_go(&self, step: Step, listed: impl Fn(&SessionRef) -> bool) -> bool {
        let mut h = self.clone();
        h.prune(listed);
        match step {
            Step::Back => h.index > 0,
            Step::Forward => h.index + 1 < h.entries.len(),
        }
    }

    /// Drops the entries but the current one whose sessions are not
    /// `listed`, then repeats of a session next to each other (which that
    /// can leave).
    fn prune(&mut self, listed: impl Fn(&SessionRef) -> bool) {
        let current = self.index;
        let mut kept: Vec<SessionRef> = Vec::with_capacity(self.entries.len());
        for (i, s) in std::mem::take(&mut self.entries).into_iter().enumerate() {
            let is_current = i == current;
            if !is_current && !listed(&s) {
                continue;
            }
            if kept.last() != Some(&s) {
                kept.push(s);
            }
            if is_current {
                self.index = kept.len() - 1;
            }
        }
        self.entries = kept;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(id: &str) -> SessionRef {
        SessionRef::new("local", id)
    }

    fn all(_: &SessionRef) -> bool {
        true
    }

    /// Visits `ids` in order.
    fn visited(ids: &[&str]) -> History {
        let mut h = History::default();
        for id in ids {
            h.shown(&s(id));
        }
        h
    }

    fn ids(h: &History) -> Vec<&str> {
        h.entries.iter().map(|s| s.id.as_str()).collect()
    }

    /// Steps and shows what it opens, as the window does.
    fn go(h: &mut History, step: Step, listed: impl Fn(&SessionRef) -> bool) -> Option<String> {
        let shown = h.entries.get(h.index).cloned();
        let target = h.go(step, shown.as_ref(), listed)?;
        h.shown(&target);
        Some(target.id)
    }

    #[test]
    fn visits_back_and_forward() {
        let mut h = visited(&["a", "b", "c"]);
        assert_eq!(ids(&h), ["a", "b", "c"]);
        assert!(h.can_go(Step::Back, all));
        assert!(!h.can_go(Step::Forward, all));
        assert_eq!(go(&mut h, Step::Back, all).as_deref(), Some("b"));
        assert_eq!(go(&mut h, Step::Back, all).as_deref(), Some("a"));
        assert!(!h.can_go(Step::Back, all));
        assert_eq!(go(&mut h, Step::Back, all), None);
        assert!(h.can_go(Step::Forward, all));
        assert_eq!(go(&mut h, Step::Forward, all).as_deref(), Some("b"));
        assert_eq!(go(&mut h, Step::Forward, all).as_deref(), Some("c"));
        assert_eq!(go(&mut h, Step::Forward, all), None);
        // Going back and forth added nothing.
        assert_eq!(ids(&h), ["a", "b", "c"]);
        assert_eq!(h.index, 2);
    }

    #[test]
    fn a_visit_after_back_drops_the_entries_ahead() {
        let mut h = visited(&["a", "b", "c"]);
        go(&mut h, Step::Back, all);
        go(&mut h, Step::Back, all);
        h.shown(&s("d"));
        assert_eq!(ids(&h), ["a", "d"]);
        assert!(!h.can_go(Step::Forward, all));
        assert_eq!(go(&mut h, Step::Back, all).as_deref(), Some("a"));
    }

    #[test]
    fn showing_the_current_session_again_adds_nothing() {
        let mut h = visited(&["a", "b", "b"]);
        assert_eq!(ids(&h), ["a", "b"]);
        go(&mut h, Step::Back, all);
        h.shown(&s("a"));
        assert_eq!(ids(&h), ["a", "b"]);
        assert!(h.can_go(Step::Forward, all));
    }

    #[test]
    fn sessions_no_longer_listed_are_skipped_and_dropped() {
        let mut h = visited(&["a", "b", "c", "d", "e"]);
        let listed = |s: &SessionRef| s.id != "b" && s.id != "d";
        assert!(h.can_go(Step::Back, listed));
        assert_eq!(go(&mut h, Step::Back, listed).as_deref(), Some("c"));
        assert_eq!(ids(&h), ["a", "c", "e"]);
        assert_eq!(go(&mut h, Step::Back, listed).as_deref(), Some("a"));
        assert_eq!(go(&mut h, Step::Forward, listed).as_deref(), Some("c"));

        // Nothing listed before: nowhere to go, and the entries go.
        let mut h = visited(&["a", "b", "c"]);
        let only_c = |s: &SessionRef| s.id == "c";
        assert!(!h.can_go(Step::Back, only_c));
        assert_eq!(go(&mut h, Step::Back, only_c), None);
        assert_eq!(ids(&h), ["c"]);

        // The current session stays even when it is gone; repeats that
        // dropping leaves next to each other merge.
        let mut h = visited(&["a", "b", "a", "c"]);
        let no_b = |s: &SessionRef| s.id != "b";
        go(&mut h, Step::Back, all);
        go(&mut h, Step::Back, all);
        assert_eq!(h.entries[h.index].id, "b");
        assert!(h.can_go(Step::Forward, only_c));
        assert!(!h.can_go(Step::Back, only_c));
        let mut h = visited(&["a", "b", "a", "c"]);
        assert_eq!(go(&mut h, Step::Back, no_b).as_deref(), Some("a"));
        assert_eq!(ids(&h), ["a", "c"]);
        assert!(!h.can_go(Step::Back, no_b));
    }

    #[test]
    fn the_history_keeps_the_last_cap_visits() {
        let names: Vec<String> = (0..CAP + 5).map(|i| format!("s{i}")).collect();
        let mut h = History::default();
        for n in &names {
            h.shown(&s(n));
        }
        assert_eq!(h.entries.len(), CAP);
        assert_eq!(h.entries[0].id, "s5");
        assert_eq!(h.entries[CAP - 1].id, format!("s{}", CAP + 4));
        assert_eq!(h.index, CAP - 1);
        assert_eq!(go(&mut h, Step::Back, all), Some(format!("s{}", CAP + 3)));
    }

    #[test]
    fn steps_in_flight_are_not_visits() {
        // Back twice before the window shows the first: both are shown
        // later, neither is a visit.
        let mut h = visited(&["a", "b", "c"]);
        let b = h.go(Step::Back, Some(&s("c")), all);
        let a = h.go(Step::Back, Some(&s("c")), all);
        assert_eq!((b, a), (Some(s("b")), Some(s("a"))));
        h.shown(&s("b"));
        h.shown(&s("a"));
        assert_eq!(ids(&h), ["a", "b", "c"]);
        assert_eq!(h.index, 0);
        // Only the last one shown (the engine skipped one): the same.
        let mut h = visited(&["a", "b", "c"]);
        h.go(Step::Back, Some(&s("c")), all);
        h.go(Step::Back, Some(&s("c")), all);
        h.shown(&s("a"));
        assert!(h.opening.is_empty());
        assert_eq!(ids(&h), ["a", "b", "c"]);
        // A step to the session shown now opens nothing.
        let mut h = visited(&["a", "b"]);
        assert_eq!(h.go(Step::Back, Some(&s("a")), all), None);
        assert_eq!(h.index, 0);
        h.shown(&s("c"));
        assert_eq!(ids(&h), ["a", "c"]);
    }

    #[test]
    fn a_step_back_to_the_session_shown_opens_it_again() {
        // Back, then Forward before the window showed the first: the window
        // would show `b` with the index on `c` (Forward enabled but doing
        // nothing) unless Forward opens `c` again.
        let mut h = visited(&["a", "b", "c"]);
        assert_eq!(h.go(Step::Back, Some(&s("c")), all), Some(s("b")));
        assert_eq!(h.go(Step::Forward, Some(&s("c")), all), Some(s("c")));
        h.shown(&s("b"));
        h.shown(&s("c"));
        assert!(h.opening.is_empty());
        assert_eq!(ids(&h), ["a", "b", "c"]);
        assert_eq!(h.index, 2);
        assert!(!h.can_go(Step::Forward, all));
        // Each step in flight opens its session, in order.
        let mut h = visited(&["a", "b", "c"]);
        assert_eq!(h.go(Step::Back, Some(&s("c")), all), Some(s("b")));
        assert_eq!(h.go(Step::Back, Some(&s("c")), all), Some(s("a")));
        assert_eq!(h.go(Step::Forward, Some(&s("c")), all), Some(s("b")));
        assert_eq!(h.opening, [s("b"), s("a"), s("b")]);
    }
}
