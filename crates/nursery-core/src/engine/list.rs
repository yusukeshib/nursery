//! The session list and its hosts: one watcher per host, the rows they
//! report, the filter, the collapsed hosts and the persisted state
//! (`state.json`).

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::Duration;

use async_executor::{LocalExecutor, Task};
use async_io::Timer;
use futures::channel::mpsc;
use futures::future::{Either, select};
use futures::{FutureExt as _, StreamExt as _};

use super::{Engine, StateFile};
use crate::filter::{Filter, SavedSession, SavedState};
use crate::pi::reducer::NoticeLevel;
use crate::sessions::{self, Direction, POLL_INTERVAL};
use crate::tags::{self, TagColor, Tags};
use crate::transport::{SessionInfo, SessionRef, SharedTransport, Transport as _};
use crate::watch::{HostEvent, HostSessions, watch_host};

/// How long changes of the session list are gathered before they are
/// applied, so a burst of them is published once. A host's first report is
/// applied at once. (Long in tests, to tell the two apart.)
pub(super) const LIST_COALESCE: Duration = if cfg!(test) {
    Duration::from_secs(2)
} else {
    Duration::from_millis(500)
};
/// How long after an answer `babysit hosts` is read again (after a failed
/// call, [`POLL_INTERVAL`]). (Short in tests.)
const HOSTS_INTERVAL: Duration = if cfg!(test) {
    Duration::from_millis(200)
} else {
    Duration::from_secs(60)
};

/// The session list across hosts, and what is persisted with it.
pub(super) struct SessionList {
    /// Shared with the host watchers' copy (see [`HostSessions::rows`]).
    pub(super) sessions: Vec<Arc<SessionInfo>>,
    /// Changes whenever `sessions` does (see [`Engine::changes`]).
    pub(super) list_rev: u64,
    /// The sessions of `sessions` (see [`super::SessionHeader::listed`]).
    pub(super) listed: Arc<BTreeSet<SessionRef>>,
    /// Remote hosts from `babysit hosts`.
    pub(super) hosts: Vec<String>,
    /// `babysit hosts` has answered once: `hosts` is the host set.
    pub(super) hosts_read: bool,
    /// This machine's tailnet host (`ts://<name>`), once babysit has told
    /// it (see [`crate::transport::Transport::self_host`]).
    pub(super) this_host: Option<String>,
    pub(super) list_error: Option<String>,
    pub(super) hosts_error: Option<String>,
    pub(super) list_loaded: bool,
    /// Session list filter, persisted to `state_file`.
    pub(super) filter: Filter,
    /// `~/.config/nursery/state.json`; `None`: not persisted.
    state_file: Option<StateFile>,
    /// Hosts whose sidebar section is closed (persisted).
    pub(super) collapsed_hosts: Vec<String>,
    /// The session opened last (persisted).
    pub(super) last_session: Option<SessionRef>,
    /// Color tags of sessions (persisted).
    pub(super) tags: Tags,
    /// Changes whenever `tags` does (rows and the filter depend on them).
    pub(super) tags_rev: u64,
    /// Hosts whose last list report was not an error: only their
    /// sessions' tags can be pruned (see [`Tags::refresh`]).
    pub(super) healthy_hosts: HashSet<String>,
}

impl SessionList {
    /// An empty list with the state persisted in `state_file` (defaults
    /// without one), and what to tell about reading it (see
    /// [`read_state`]).
    pub(super) fn load(mut state_file: Option<StateFile>) -> (Self, Option<(NoticeLevel, String)>) {
        let (state, error) = match state_file.as_mut() {
            None => (SavedState::default(), None),
            Some(file) => read_state(file),
        };
        let list = Self {
            sessions: Vec::new(),
            list_rev: 0,
            listed: Arc::default(),
            hosts: Vec::new(),
            hosts_read: false,
            this_host: None,
            list_error: None,
            hosts_error: None,
            list_loaded: false,
            filter: state.filter,
            state_file,
            collapsed_hosts: state.collapsed_hosts,
            last_session: state.last_session.map(|s| SessionRef::new(s.host, s.id)),
            tags: state.tags,
            tags_rev: 0,
            healthy_hosts: HashSet::new(),
        };
        (list, error)
    }

    /// The list row of `session`.
    pub(super) fn row(&self, session: &SessionRef) -> Option<&SessionInfo> {
        self.sessions
            .iter()
            .find(|s| s.host == session.host && s.id == session.id)
            .map(|s| &**s)
    }

    pub(super) fn is_listed(&self, session: &SessionRef) -> bool {
        self.row(session).is_some()
    }

    /// The session's title from its list row.
    pub(super) fn title_of(&self, session: &SessionRef) -> Option<&str> {
        self.row(session).and_then(|s| s.title.as_deref())
    }

    /// Whether nursery reads sessions from `host` (resolved, see
    /// [`crate::link::resolve`]): `local`, a host `babysit hosts` names, or
    /// one with listed rows.
    pub(super) fn knows_host(&self, host: &str) -> bool {
        host == "local"
            || self.hosts.iter().any(|h| h == host)
            || self.sessions.iter().any(|s| s.host == host)
    }

    /// Whether `host` is known ([`Self::knows_host`]) or may still turn out
    /// to be: any host before `babysit hosts` has answered, and a `ts://`
    /// host, which may be this machine, before its tailnet name is known.
    pub(super) fn may_know_host(&self, host: &str) -> bool {
        self.knows_host(host)
            || !self.hosts_read
            || (self.this_host.is_none() && host.starts_with("ts://"))
    }

    /// `local`, then the remote hosts.
    pub(super) fn host_options(&self) -> Vec<String> {
        let mut out = vec!["local".to_owned()];
        out.extend(self.hosts.iter().filter(|h| *h != "local").cloned());
        out
    }

    /// Hosts in sidebar order: `local`, `babysit hosts`, then hosts only
    /// seen in the list; only the filter's hosts when it names some.
    pub(super) fn sidebar_hosts(&self) -> Vec<String> {
        let mut out = self.host_options();
        for s in &self.sessions {
            if !out.contains(&s.host) {
                out.push(s.host.clone());
            }
        }
        if !self.filter.hosts.is_empty() {
            out.retain(|h| self.filter.hosts.contains(h));
        }
        out
    }

    /// Saves what is persisted, unless it is not (or only read). The error
    /// says why it could not be saved.
    fn save(&self) -> Result<(), String> {
        let Some(StateFile {
            path,
            read_only: false,
        }) = &self.state_file
        else {
            return Ok(());
        };
        let state = SavedState {
            filter: self.filter.clone(),
            collapsed_hosts: self.collapsed_hosts.clone(),
            last_session: self.last_session.as_ref().map(|s| SavedSession {
                host: s.host.clone(),
                id: s.id.clone(),
            }),
            tags: self.tags.clone(),
        };
        // Through a file beside it, renamed over it once complete: a crash
        // or a full disk while writing leaves the old file, never a part.
        let tmp = with_suffix(path, ".tmp");
        let write = || -> std::io::Result<()> {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(state.to_json().as_bytes())?;
            f.sync_all()?;
            std::fs::rename(&tmp, path)
        };
        write().map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            format!("cannot save {}: {e}", path.display())
        })
    }
}

/// Reads the persisted state. What this nursery cannot read is never
/// overwritten with defaults: an invalid file is moved aside to
/// `state.json.bad`, and a copy of one that lost values (a newer nursery's
/// kinds, colors or fields) is kept there. When that fails, or the file
/// cannot be read, nothing is saved in this run (`file` becomes
/// read-only). Returns the state and what to tell about it.
fn read_state(file: &mut StateFile) -> (SavedState, Option<(NoticeLevel, String)>) {
    let path = file.path.clone();
    let bad = with_suffix(&path, ".bad");
    let shown = path.display();
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return (SavedState::default(), None);
        }
        Err(e) => {
            file.read_only = true;
            let text = format!("cannot read {shown}: {e}; default filter in use, not saved");
            return (SavedState::default(), Some((NoticeLevel::Error, text)));
        }
    };
    match SavedState::parse(&text) {
        Ok((state, dropped)) if dropped.is_empty() => (state, None),
        Ok((state, dropped)) => {
            let what = format!("{shown}: left out {}", dropped.join("; "));
            let text = if file.read_only {
                what
            } else {
                match std::fs::copy(&path, &bad) {
                    Ok(_) => format!("{what} (the file is kept as {})", bad.display()),
                    Err(e) => {
                        file.read_only = true;
                        format!("{what}; not saved (cannot keep a copy: {e})")
                    }
                }
            };
            (state, Some((NoticeLevel::Warning, text)))
        }
        Err(e) => {
            let what = format!("{shown} is invalid ({e}); default filter in use");
            let text = if file.read_only {
                what
            } else {
                match std::fs::rename(&path, &bad) {
                    Ok(()) => format!("{what}; moved to {}", bad.display()),
                    Err(e) => {
                        file.read_only = true;
                        format!("{what}, not saved (cannot move it aside: {e})")
                    }
                }
            };
            (SavedState::default(), Some((NoticeLevel::Error, text)))
        }
    }
}

/// `path` with `suffix` added to its file name.
fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

impl Engine {
    /// Starts the session list, with a transport (see [`watch_sessions`]).
    pub(super) fn start_list(&mut self) {
        if let Some(t) = self.transport.clone() {
            let this_host = t.clone();
            self.pollers = vec![
                self.spawn_task(|weak| watch_sessions(weak, t)),
                self.spawn_task(|weak| read_this_host(weak, this_host)),
            ];
        }
    }

    /// Sets this machine's tailnet host. A link waiting for a session on
    /// that host waits for it here instead (see
    /// [`crate::link::resolve`]).
    pub(super) fn set_this_host(&mut self, host: String) {
        self.list.this_host = Some(host);
        if let Some(p) = &self.pending_open
            && p.link
            && self.list.this_host.as_ref() == Some(&p.session.host)
        {
            let id = p.session.id.clone();
            self.pending_open = None;
            self.open_link(SessionRef::new("local", id), None);
        }
    }

    /// The rows of every host (see [`watch_sessions`]). `loaded`: every
    /// known host has reported (`$.deck.list_loaded`, which stays set once
    /// it is).
    pub(super) fn set_sessions(&mut self, rows: Vec<Arc<SessionInfo>>, loaded: bool) {
        let list = &mut self.list;
        let loaded = loaded || list.list_loaded;
        // Unchanged list (the usual case): nothing to publish. Rows shared
        // with the last list compare by pointer.
        if loaded == list.list_loaded && rows == list.sessions {
            return;
        }
        if rows != list.sessions {
            list.listed = Arc::new(
                rows.iter()
                    .map(|s| SessionRef::new(s.host.clone(), s.id.clone()))
                    .collect(),
            );
            list.sessions = rows;
            list.list_rev += 1;
        }
        list.list_loaded = loaded;
        self.refresh_tags();
        self.drop_ended_waiting();
        // Hosts report separately: a session waiting for its row opens once
        // the row is there.
        if let Some(p) = &self.pending_open
            && self.list.is_listed(&p.session)
        {
            let p = self.pending_open.take().expect("pending");
            self.open_session(p.session);
        }
        if let Some(s) = self.pending_restore.take() {
            if self.list.is_listed(&s) {
                self.open_session(s);
            } else {
                self.pending_restore = Some(s);
            }
        }
        self.follow_open_row();
        self.mark();
    }

    fn set_hosts(&mut self, result: anyhow::Result<Vec<String>>) {
        match result {
            Ok(hosts) => {
                self.list.hosts = hosts;
                self.list.hosts_read = true;
                self.list.hosts_error = None;
            }
            Err(e) => self.list.hosts_error = Some(format!("babysit hosts failed: {e:#}")),
        }
        self.mark();
    }

    /// Changes the filter and saves it when it changed.
    pub(super) fn change_filter(
        &mut self,
        f: impl FnOnce(&mut Filter) -> Result<(), String>,
    ) -> Result<(), String> {
        let mut next = self.list.filter.clone();
        if let Err(e) = f(&mut next) {
            return self.fail(e);
        }
        if next == self.list.filter {
            return Ok(());
        }
        self.list.filter = next;
        self.save_state();
        Ok(())
    }

    /// Opens the session of the sidebar row before or after the open
    /// session's (the rows the filter shows, without those of closed host
    /// sections). Nothing past either end; with no row of the open session,
    /// the first row going down and the last going up.
    pub(super) fn open_adjacent_session(&mut self, direction: Direction) {
        let list = &self.list;
        let shown = list.filter.apply(&list.sessions, &list.tags);
        let rows = sessions::sidebar_sessions(&shown, &list.sidebar_hosts(), &list.collapsed_hosts);
        let current = self.current_ref();
        if let Some(s) = sessions::adjacent(&rows, current.as_ref(), direction) {
            self.open_session(s.clone());
        }
    }

    /// Opens or closes the sidebar section of `host`.
    pub(super) fn toggle_host(&mut self, host: String) {
        let collapsed = &mut self.list.collapsed_hosts;
        match collapsed.iter().position(|h| *h == host) {
            Some(i) => {
                collapsed.remove(i);
            }
            None => collapsed.push(host),
        }
        self.save_state();
    }

    /// Sets a session's color tag (its current color clears it).
    pub(super) fn set_tag(&mut self, host: &str, id: &str, color: TagColor) -> Result<(), String> {
        self.list.tags.set(host, id, color, tags::now());
        self.list.tags_rev += 1;
        self.save_state();
        Ok(())
    }

    /// Notes which tagged sessions are listed and prunes the tags of
    /// sessions gone for long from hosts whose list is read fine; saves
    /// when that changed anything.
    fn refresh_tags(&mut self) {
        let list = &mut self.list;
        if list.tags.is_empty() {
            return;
        }
        let listed: HashSet<String> = list
            .sessions
            .iter()
            .map(|s| tags::key(&s.host, &s.id))
            .collect();
        if list.tags.refresh(&listed, &list.healthy_hosts, tags::now()) {
            list.tags_rev += 1;
            self.save_state();
        }
    }

    /// Saves the persisted state; a failure is shown as an error notice.
    pub(super) fn save_state(&mut self) {
        if let Err(text) = self.list.save() {
            self.notify(NoticeLevel::Error, text);
        }
    }
}

/// Reads this machine's tailnet host from babysit, again every
/// [`HOSTS_INTERVAL`] until it has one: a `babysit serve` that is not on
/// the tailnet yet can join later. Once known, it is kept.
async fn read_this_host(weak: Weak<RefCell<Engine>>, transport: SharedTransport) {
    let mut told = false;
    loop {
        match transport.self_host().await {
            Ok(Some(host)) => {
                if let Some(e) = weak.upgrade() {
                    e.borrow_mut().set_this_host(host);
                }
                return;
            }
            Ok(None) => {}
            // Once: without a serve it fails every time.
            Err(e) if !std::mem::replace(&mut told, true) => {
                eprintln!("nursery: no tailnet host of this machine yet: {e:#}");
            }
            Err(_) => {}
        }
        if weak.strong_count() == 0 {
            return;
        }
        Timer::after(HOSTS_INTERVAL).await;
    }
}

/// What [`watch_sessions`] waits for.
enum WatchMsg {
    /// `babysit hosts` answered.
    Hosts(anyhow::Result<Vec<String>>),
    Event(String, HostEvent),
}

/// The host set, its watchers and what they reported.
struct Watch {
    transport: SharedTransport,
    tx: mpsc::UnboundedSender<(String, HostEvent)>,
    watchers: HashMap<String, Task<()>>,
    state: HostSessions,
    /// `local` and the hosts of `babysit hosts`, once it has answered (only
    /// `local` while it has only failed).
    known: Option<Vec<String>>,
    /// The hosts known so far, for the next `babysit hosts` (see
    /// [`crate::transport::Transport::hosts`]).
    seeds: Rc<RefCell<Vec<String>>>,
    /// A `babysit hosts` result for `$.hosts` not given to the engine yet.
    hosts: Option<anyhow::Result<Vec<String>>>,
    changed: bool,
}

impl Watch {
    /// Follows `host`, unless it is followed already.
    fn watch(&mut self, ex: &LocalExecutor<'static>, host: &str) {
        if self.watchers.contains_key(host) {
            return;
        }
        let (t, tx, h) = (self.transport.clone(), self.tx.clone(), host.to_owned());
        let task = ex.spawn(async move { watch_host(&t, h, tx).await });
        self.watchers.insert(host.to_owned(), task);
    }

    /// Applies `msg`. Returns true when it should be published at once: a
    /// host's first report, or a change of the host set (or of whether it
    /// can be read).
    fn apply(&mut self, ex: &LocalExecutor<'static>, msg: WatchMsg) -> bool {
        match msg {
            WatchMsg::Hosts(Ok(hosts)) => {
                let mut known = vec!["local".to_owned()];
                for h in hosts {
                    if !known.contains(&h) {
                        known.push(h);
                    }
                }
                // Hosts that left the set take their watcher (and its
                // events process) and rows along.
                let gone: Vec<String> = self
                    .watchers
                    .keys()
                    .filter(|h| !known.contains(h))
                    .cloned()
                    .collect();
                for h in &gone {
                    self.watchers.remove(h);
                    self.changed |= self.state.remove_host(h);
                }
                for h in &known {
                    self.watch(ex, h);
                }
                let first = self.known.as_ref() != Some(&known);
                let recovered = matches!(self.hosts, Some(Err(_)));
                self.hosts = Some(Ok(known[1..].to_vec()));
                self.seeds.replace(known.clone());
                self.known = Some(known);
                first || recovered || !gone.is_empty()
            }
            WatchMsg::Hosts(Err(e)) => {
                // The last host set stays (at first only `local`).
                let first = self.known.is_none();
                self.known.get_or_insert_with(|| vec!["local".to_owned()]);
                self.hosts = Some(Err(e));
                first
            }
            // Late events of a watcher that was removed.
            WatchMsg::Event(host, _) if !self.watchers.contains_key(&host) => false,
            WatchMsg::Event(host, ev) => {
                let first = !self.state.reported(&host);
                self.changed |= self.state.apply(&host, ev);
                first
            }
        }
    }

    /// Every known host has reported (its snapshot, or an error).
    fn loaded(&self) -> bool {
        self.known
            .as_ref()
            .is_some_and(|k| k.iter().all(|h| self.state.reported(h)))
    }
}

/// Keeps the session list current: the one owner of the host set. It
/// follows `local` from the start, reads `babysit hosts` ([`HOSTS_INTERVAL`]
/// after each answer, [`POLL_INTERVAL`] after each failed call)
/// and keeps one watcher per host ([`watch_host`]: `babysit events`, or
/// polling where a host has none), adding and removing watchers, rows and
/// `$.hosts` as hosts come and go. A host's first report and host set
/// changes are published at once; later changes are gathered for
/// [`LIST_COALESCE`]. The list is loaded once every known host has
/// reported.
async fn watch_sessions(weak: Weak<RefCell<Engine>>, transport: SharedTransport) {
    let (tx, rx) = mpsc::unbounded::<(String, HostEvent)>();
    let (hosts_tx, hosts_rx) = mpsc::unbounded::<anyhow::Result<Vec<String>>>();
    let seeds = Rc::new(RefCell::new(vec!["local".to_owned()]));
    let mut w = Watch {
        transport: transport.clone(),
        tx,
        watchers: HashMap::new(),
        state: HostSessions::default(),
        known: None,
        seeds: seeds.clone(),
        hosts: None,
        changed: false,
    };
    let ex = match weak.upgrade() {
        Some(e) => e.borrow().ex.clone(),
        None => return,
    };
    w.watch(&ex, "local");
    // A slow `hosts` call does not hold up the host events.
    let _hosts = ex.spawn(async move {
        loop {
            let known = seeds.borrow().clone();
            let r = transport.hosts(&known).await;
            let ok = r.is_ok();
            if hosts_tx.unbounded_send(r).is_err() {
                return;
            }
            Timer::after(if ok { HOSTS_INTERVAL } else { POLL_INTERVAL }).await;
        }
    });
    drop(ex);
    let mut msgs = futures::stream::select(
        rx.map(|(host, ev)| WatchMsg::Event(host, ev)),
        hosts_rx.map(WatchMsg::Hosts),
    );
    let mut loaded = false;
    loop {
        let Some(msg) = msgs.next().await else { return };
        let Some(ex) = weak.upgrade().map(|e| e.borrow().ex.clone()) else {
            return;
        };
        if !w.apply(&ex, msg) {
            // Gather later changes, unless a host reports first meanwhile.
            let timer = Timer::after(LIST_COALESCE);
            futures::pin_mut!(timer);
            loop {
                match select(timer.as_mut(), msgs.next()).await {
                    Either::Left(_) => break,
                    Either::Right((None, _)) => return,
                    Either::Right((Some(msg), _)) => {
                        if w.apply(&ex, msg) {
                            break;
                        }
                    }
                }
            }
        }
        // What else has arrived.
        while let Some(Some(msg)) = msgs.next().now_or_never() {
            w.apply(&ex, msg);
        }
        drop(ex);
        let state = &w.state;
        let error = (!state.errors.is_empty()).then(|| {
            state
                .errors
                .iter()
                .map(|(h, e)| format!("{}: {e}", sessions::host_label(h)))
                .collect::<Vec<_>>()
                .join("; ")
        });
        let Some(e) = weak.upgrade() else { return };
        let mut e = e.borrow_mut();
        if let Some(r) = w.hosts.take() {
            e.set_hosts(r);
        }
        if error != e.list.list_error {
            e.list.list_error = error;
            e.mark();
        }
        e.list.healthy_hosts = w
            .known
            .iter()
            .flatten()
            .filter(|h| state.reported(h) && !state.errors.contains_key(*h))
            .cloned()
            .collect();
        let now_loaded = w.loaded();
        if std::mem::take(&mut w.changed) || now_loaded != loaded {
            e.set_sessions(state.rows(), now_loaded);
        }
        loaded = now_loaded;
    }
}
