//! Updates of nursery.app from GitHub Releases.
//!
//! Only when nursery runs from an app bundle (`<X>.app/Contents/MacOS/nursery`)
//! with a numeric `CFBundleVersion` (a release build, see
//! `scripts/release.sh`); otherwise nothing here runs. A background thread
//! asks the GitHub API for the latest release shortly after launch, then
//! every 30 minutes, and when the window becomes active after 30 minutes
//! without a check, or at once for Check for Updates… in the app menu,
//! which reports its result either way (see [`Checker`]). When its build number N (tag `v0.1.<N>`) is greater than
//! the running bundle's `CFBundleVersion`, it downloads the release's
//! `nursery-0.1.<N>-arm64.dmg` into `~/Library/Caches/nursery/updates`,
//! copies `nursery.app` out of it and verifies the copy: a valid, strict
//! code signature, team `4TZUUASNPN`, identifier `com.yusukeshib.nursery`,
//! accepted by Gatekeeper as notarized, and `CFBundleVersion` N. Only then
//! is it offered ([`Staged`]); a build that fails any check is discarded
//! and never offered.
//!
//! Installing ([`install`]) happens only when the user clicks Restart to
//! Update: the staged app is copied next to the running bundle, checked
//! again, swapped in with renames in that directory (the old bundle is put
//! back when a step fails), and nursery reopens itself ([`relaunch`]).
//!
//! `nursery update` ([`cli`]) runs the same steps from the command line:
//! the same release lookup, download and verification ([`prepare`]) and
//! install ([`install`]), then quits a running instance of that bundle and
//! reopens it.
//!
//! HTTP goes through `/usr/bin/curl`: nursery has no HTTP client on macOS
//! (the `reqwest` in `Cargo.lock` is only built for other targets), and a
//! TLS stack for a request every 30 minutes is not worth its build time and
//! size, while curl is part of macOS and uses the system's certificates.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use serde::Deserialize;

/// The repository whose releases update nursery.
const REPO: &str = "yusukeshib/nursery";
/// The Developer ID team every release is signed by.
pub const TEAM_ID: &str = "4TZUUASNPN";
/// The bundle identifier (and code signing identifier) of nursery.app.
const BUNDLE_ID: &str = "com.yusukeshib.nursery";
/// The app inside the release DMG.
const APP_NAME: &str = "nursery.app";

/// The first check, after launch.
const FIRST_CHECK: Duration = Duration::from_secs(15);
/// Between checks. Releases are cut on every merge, so this is short;
/// unauthenticated GitHub API requests are limited to 60 an hour per IP.
pub const INTERVAL: Duration = Duration::from_secs(30 * 60);
/// The first retry after a failed check (offline, rate limited); doubled
/// up to [`INTERVAL`] while checks keep failing.
pub const RETRY: Duration = Duration::from_secs(15 * 60);
/// The least time between checks started by the window becoming active.
pub const ACTIVATION_THROTTLE: Duration = Duration::from_secs(5 * 60);

const CURL: &str = "/usr/bin/curl";
const HDIUTIL: &str = "/usr/bin/hdiutil";
const DITTO: &str = "/usr/bin/ditto";
const CODESIGN: &str = "/usr/bin/codesign";
const SPCTL: &str = "/usr/sbin/spctl";
const PLUTIL: &str = "/usr/bin/plutil";
const SHASUM: &str = "/usr/bin/shasum";
const OPEN: &str = "/usr/bin/open";

/// The running app bundle.
#[derive(Debug, Clone, PartialEq)]
pub struct Bundle {
    /// `…/nursery.app`.
    pub path: PathBuf,
    /// Its `CFBundleVersion`: the release's N.
    pub build: u64,
}

impl Bundle {
    /// The bundle nursery runs from, when it runs from one that can be
    /// updated: not a plain binary (`cargo run`), not a translocated copy
    /// (read-only), and with a numeric `CFBundleVersion` (a local
    /// `scripts/bundle.sh` build has the Cargo version there).
    pub fn running() -> Option<Bundle> {
        let exe = std::env::current_exe().ok()?.canonicalize().ok()?;
        let path = bundle_of_executable(&exe)?;
        if path
            .components()
            .any(|c| c.as_os_str() == "AppTranslocation")
        {
            log(format!(
                "{} runs translocated (read-only); move it to Applications to get updates",
                path.display()
            ));
            return None;
        }
        match bundle_build(&path) {
            Ok(build) => Some(Bundle { path, build }),
            Err(e) => {
                log(format!("no update checks for {}: {e:#}", path.display()));
                None
            }
        }
    }
}

/// The bundle of an executable at `<X>.app/Contents/MacOS/nursery`.
pub fn bundle_of_executable(exe: &Path) -> Option<PathBuf> {
    if exe.file_name()? != "nursery" {
        return None;
    }
    let macos = exe.parent()?;
    let contents = macos.parent()?;
    let app = contents.parent()?;
    let is_app = app.extension().is_some_and(|e| e == "app");
    (macos.file_name()? == "MacOS" && contents.file_name()? == "Contents" && is_app)
        .then(|| app.to_path_buf())
}

/// `CFBundleVersion` of an XML property list.
pub fn plist_bundle_version(plist: &str) -> Option<&str> {
    let key = plist.find("<key>CFBundleVersion</key>")? + "<key>CFBundleVersion</key>".len();
    let rest = plist[key..].trim_start();
    let value = rest.strip_prefix("<string>")?;
    let end = value.find("</string>")?;
    Some(value[..end].trim())
}

/// The numeric `CFBundleVersion` of the bundle at `app`.
pub fn bundle_build(app: &Path) -> Result<u64> {
    let path = app.join("Contents/Info.plist");
    let bytes = std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
    // A binary property list (bundle.sh writes XML, but a copy may have
    // been converted) is converted to XML first.
    let xml = if bytes.starts_with(b"bplist") {
        let out = run(Command::new(PLUTIL).args([
            OsStr::new("-convert"),
            OsStr::new("xml1"),
            OsStr::new("-o"),
            OsStr::new("-"),
            path.as_os_str(),
        ]))?;
        String::from_utf8_lossy(&out.stdout).into_owned()
    } else {
        String::from_utf8_lossy(&bytes).into_owned()
    };
    let version = plist_bundle_version(&xml)
        .with_context(|| format!("no CFBundleVersion in {}", path.display()))?;
    version
        .parse()
        .map_err(|_| anyhow!("CFBundleVersion {version:?} is not a release build number"))
}

// ---------------------------------------------------------------------------
// Releases

/// A release with a build newer than the running one.
#[derive(Debug, Clone, PartialEq)]
pub struct Release {
    /// N of `v0.1.<N>`.
    pub build: u64,
    /// `0.1.<N>`.
    pub version: String,
    /// The DMG's name, download URL, size and SHA-256 (when GitHub reports
    /// a digest).
    pub asset: String,
    pub url: String,
    pub size: u64,
    pub sha256: Option<String>,
}

#[derive(Deserialize)]
struct GhRelease {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<GhAsset>,
}

#[derive(Deserialize)]
struct GhAsset {
    name: String,
    browser_download_url: String,
    size: u64,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    digest: Option<String>,
}

/// N of a release tag `v0.1.<N>`.
pub fn tag_build(tag: &str) -> Option<u64> {
    let n = tag.strip_prefix("v0.1.")?;
    (!n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        .then(|| n.parse().ok())
        .flatten()
}

/// The release in `json` (GitHub's `releases/latest`) when it is newer than
/// build `than` and has the arm64 DMG; `None` for an older or equal build
/// or no usable release (see [`latest_release`]).
#[cfg(test)]
pub fn newer_release(json: &[u8], than: u64) -> Result<Option<Release>> {
    Ok(latest_release(json)?.filter(|r| is_update(than, r)))
}

/// Whether `release` updates build `installed`.
pub fn is_update(installed: u64, release: &Release) -> bool {
    release.build > installed
}

/// The release in `json` (GitHub's `releases/latest`) with its arm64 DMG;
/// `None` for a draft, a prerelease, a tag that is not `v0.1.<N>`, or no
/// uploaded DMG.
pub fn latest_release(json: &[u8]) -> Result<Option<Release>> {
    let release: GhRelease = serde_json::from_slice(json).context("parsing the release")?;
    if release.draft || release.prerelease {
        return Ok(None);
    }
    let Some(build) = tag_build(&release.tag_name) else {
        return Ok(None);
    };
    let version = format!("0.1.{build}");
    let name = format!("nursery-{version}-arm64.dmg");
    let Some(asset) = release
        .assets
        .into_iter()
        .find(|a| a.name == name && a.state.as_deref().is_none_or(|s| s == "uploaded"))
    else {
        return Ok(None);
    };
    let sha256 = asset
        .digest
        .as_deref()
        .and_then(|d| d.strip_prefix("sha256:"))
        .map(str::to_ascii_lowercase);
    Ok(Some(Release {
        build,
        version,
        asset: asset.name,
        url: asset.browser_download_url,
        size: asset.size,
        sha256,
    }))
}

// ---------------------------------------------------------------------------
// Checking, downloading and verifying

/// A verified update, staged for [`install`].
#[derive(Debug, Clone, PartialEq)]
pub struct Staged {
    pub build: u64,
    /// `0.1.<N>`.
    pub version: String,
    /// The verified `nursery.app`.
    pub app: PathBuf,
}

/// Why a check found no update.
pub enum Failure {
    /// Try again later (offline, rate limited, a failed download).
    Retry(anyhow::Error),
    /// This build failed verification: never offer it.
    Reject(u64, anyhow::Error),
}

impl Failure {
    pub fn into_error(self) -> anyhow::Error {
        match self {
            Failure::Retry(e) => e,
            Failure::Reject(build, e) => e.context(format!("0.1.{build} failed verification")),
        }
    }
}

/// What a check found, reported to the window.
#[derive(Debug, Clone, PartialEq)]
pub enum Report {
    /// A verified update newer than the last one offered (any check).
    Ready(Staged),
    /// Nothing newer than the newest build offered or running; `version`
    /// is the running one (`0.1.<N>`). Only for [`Checker::check_now`].
    UpToDate { version: String },
    /// The check failed. Only for [`Checker::check_now`] (periodic checks
    /// only log failures).
    Failed(String),
}

/// A request to the update thread.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Request {
    /// The window became active (see [`Checker::activated`]).
    Activated,
    /// Check for Updates…: check at once and report the result.
    CheckNow,
}

/// Checks for updates of `bundle` on a background thread for as long as
/// nursery runs; `report` gets every verified update newer than the last,
/// and the result of every check asked for with [`Checker::check_now`].
/// The returned [`Checker`] asks for an early check when the app becomes
/// active, or for one at once.
pub fn spawn(bundle: Bundle, report: impl Fn(Report) + Send + 'static) -> Checker {
    let (checker, rx) = Checker::channel();
    let spawned = std::thread::Builder::new()
        .name("nursery-update".into())
        .spawn(move || check_forever(bundle, rx, report));
    if let Err(e) = spawned {
        log(format!("could not start the update thread: {e}"));
    }
    checker
}

/// Sends [`Request`]s to the update thread.
#[derive(Clone)]
pub struct Checker {
    tx: mpsc::Sender<Request>,
}

impl Checker {
    /// A checker and the receiving end its requests go to.
    pub fn channel() -> (Checker, mpsc::Receiver<Request>) {
        let (tx, rx) = mpsc::channel();
        (Checker { tx }, rx)
    }

    /// The window became active: the update thread checks now when the
    /// last successful check is [`INTERVAL`] old or older (a Mac that slept
    /// does not run the periodic timer) and no check started in the last
    /// [`ACTIVATION_THROTTLE`] (see [`activation_due`]).
    pub fn activated(&self) {
        let _ = self.tx.send(Request::Activated);
    }

    /// Check for Updates…: the update thread checks at once (also before
    /// the first periodic check) and reports the result, whatever it is.
    /// False when the thread is gone (no report will come).
    pub fn check_now(&self) -> bool {
        self.tx.send(Request::CheckNow).is_ok()
    }
}

/// Whether the window becoming active at `now` starts a check: the last
/// check that reached GitHub (`checked`) is at least [`INTERVAL`] old (or
/// none did yet), and the last attempt (`attempted`) at least
/// [`ACTIVATION_THROTTLE`] old. Wall-clock times, so time asleep counts; a
/// time in the future (the clock was set back) counts as just now.
pub fn activation_due(
    now: SystemTime,
    checked: Option<SystemTime>,
    attempted: Option<SystemTime>,
) -> bool {
    let age = |t: Option<SystemTime>| t.map(|t| now.duration_since(t).unwrap_or(Duration::ZERO));
    age(checked).is_none_or(|a| a >= INTERVAL)
        && age(attempted).is_none_or(|a| a >= ACTIVATION_THROTTLE)
}

/// `~/Library/Caches/nursery/updates`.
pub fn cache_dir() -> PathBuf {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    home.join("Library/Caches/nursery/updates")
}

fn check_forever(bundle: Bundle, requests: mpsc::Receiver<Request>, report: impl Fn(Report)) {
    let dir = cache_dir();
    // Activations before the first check are dropped: it is recent. Check
    // for Updates… does not wait for it.
    let mut manual = wait_for_first(&requests);
    // The newest build offered (or running): only newer ones are offered.
    let mut offered = bundle.build;
    let mut rejected = HashSet::new();
    let mut retry = RETRY;
    // The last check that reached GitHub, and the last attempt.
    let mut checked = None;
    let mut attempted;
    loop {
        attempted = Some(SystemTime::now());
        let result = check(&dir, offered, &rejected);
        if !matches!(result, Err(Failure::Retry(_))) {
            checked = attempted;
        }
        let wait = match result {
            Ok(Some(staged)) => {
                log(format!(
                    "{} is verified and ready ({})",
                    staged.version,
                    staged.app.display()
                ));
                offered = staged.build;
                report(Report::Ready(staged));
                retry = RETRY;
                INTERVAL
            }
            Ok(None) => {
                if manual {
                    report(Report::UpToDate {
                        version: format!("0.1.{}", bundle.build),
                    });
                }
                retry = RETRY;
                INTERVAL
            }
            Err(Failure::Retry(e)) => {
                log(format!(
                    "check failed, retrying in {} min: {e:#}",
                    retry.as_secs() / 60
                ));
                if manual {
                    report(Report::Failed(format!("{e:#}")));
                }
                let wait = retry;
                retry = (retry * 2).min(INTERVAL);
                wait
            }
            Err(Failure::Reject(build, e)) => {
                log(format!(
                    "0.1.{build} discarded, it failed verification: {e:#}"
                ));
                if manual {
                    report(Report::Failed(format!(
                        "0.1.{build} failed verification: {e:#}"
                    )));
                }
                rejected.insert(build);
                retry = RETRY;
                INTERVAL
            }
        };
        manual = wait_for_next(&requests, wait, checked, attempted);
    }
}

/// Waits [`FIRST_CHECK`] (activations are dropped), or less on
/// [`Request::CheckNow`]. Whether the check was asked for.
fn wait_for_first(requests: &mpsc::Receiver<Request>) -> bool {
    let deadline = Instant::now() + FIRST_CHECK;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match requests.recv_timeout(left) {
            Ok(Request::CheckNow) => return true,
            Ok(Request::Activated) => {}
            Err(RecvTimeoutError::Timeout) => return false,
            Err(RecvTimeoutError::Disconnected) => {
                std::thread::sleep(left);
                return false;
            }
        }
    }
}

/// Waits `wait`, or less when the window becomes active and a check is
/// due (see [`activation_due`]) or Check for Updates… asks for one.
/// Whether the next check was asked for ([`Request::CheckNow`]).
fn wait_for_next(
    requests: &mpsc::Receiver<Request>,
    wait: Duration,
    checked: Option<SystemTime>,
    attempted: Option<SystemTime>,
) -> bool {
    let deadline = Instant::now() + wait;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match requests.recv_timeout(left) {
            Ok(Request::CheckNow) => {
                log("Check for Updates, checking now");
                return true;
            }
            Ok(Request::Activated) if activation_due(SystemTime::now(), checked, attempted) => {
                log("the app became active, checking now");
                return false;
            }
            Ok(Request::Activated) => {}
            Err(RecvTimeoutError::Timeout) => return false,
            // The window is gone: only the timer remains.
            Err(RecvTimeoutError::Disconnected) => {
                std::thread::sleep(left);
                return false;
            }
        }
    }
}

/// One check: the latest release, downloaded and verified when newer than
/// `than`.
fn check(dir: &Path, than: u64, rejected: &HashSet<u64>) -> Result<Option<Staged>, Failure> {
    let release = match fetch_latest().map_err(Failure::Retry)? {
        Some(r) if is_update(than, &r) && !rejected.contains(&r.build) => r,
        _ => return Ok(None),
    };
    prepare(&release, dir, &|_| {}).map(Some)
}

/// The latest release (GitHub API, unauthenticated), see [`latest_release`].
pub fn fetch_latest() -> Result<Option<Release>> {
    let url = format!("https://api.github.com/repos/{REPO}/releases/latest");
    let json = curl(&url, None, Duration::from_secs(60))?;
    latest_release(&json)
}

/// Downloads `release` into `dir`, copies its app out and verifies it
/// (see [`verify`]); `progress` gets a line per step. A build that fails
/// verification is removed again.
pub fn prepare(release: &Release, dir: &Path, progress: &dyn Fn(&str)) -> Result<Staged, Failure> {
    std::fs::create_dir_all(dir)
        .with_context(|| format!("creating {}", dir.display()))
        .map_err(Failure::Retry)?;
    clean_leftovers(dir);
    progress(&format!("Downloading {}", release.asset));
    let dmg = download(release, dir)?;
    progress("Verifying (signature, team, notarization, version)");
    let staged = stage(release, &dmg, dir).map_err(|e| {
        let _ = std::fs::remove_file(&dmg);
        let _ = std::fs::remove_dir_all(dir.join(&release.version));
        Failure::Reject(release.build, e)
    })?;
    remove_other_versions(dir, release);
    progress(&format!("Verified {}", staged.app.display()));
    Ok(staged)
}

/// The release's DMG in `dir`, downloaded unless it is there already; its
/// size and SHA-256 (when known) are checked.
fn download(release: &Release, dir: &Path) -> Result<PathBuf, Failure> {
    let dmg = dir.join(&release.asset);
    if dmg.exists() && check_download(release, &dmg).is_ok() {
        return Ok(dmg);
    }
    let _ = std::fs::remove_file(&dmg);
    let part = dir.join(format!("{}.part", release.asset));
    curl(&release.url, Some(&part), Duration::from_secs(30 * 60)).map_err(|e| {
        let _ = std::fs::remove_file(&part);
        Failure::Retry(e)
    })?;
    if let Err(e) = check_download(release, &part) {
        let _ = std::fs::remove_file(&part);
        return Err(Failure::Reject(release.build, e));
    }
    std::fs::rename(&part, &dmg)
        .with_context(|| format!("renaming {}", part.display()))
        .map_err(Failure::Retry)?;
    Ok(dmg)
}

fn check_download(release: &Release, file: &Path) -> Result<()> {
    let size = std::fs::metadata(file)?.len();
    ensure!(
        size == release.size,
        "{} has {size} bytes, the release says {}",
        release.asset,
        release.size
    );
    if let Some(expected) = &release.sha256 {
        let out = run(Command::new(SHASUM)
            .args([OsStr::new("-a"), OsStr::new("256")])
            .arg(file))?;
        let text = String::from_utf8_lossy(&out.stdout);
        let actual = text.split_whitespace().next().unwrap_or_default();
        ensure!(
            actual.eq_ignore_ascii_case(expected),
            "{} has SHA-256 {actual}, the release says {expected}",
            release.asset
        );
    }
    Ok(())
}

/// Copies `nursery.app` out of the DMG into `<dir>/<version>/` and
/// verifies it.
fn stage(release: &Release, dmg: &Path, dir: &Path) -> Result<Staged> {
    let stage = dir.join(&release.version);
    if stage.exists() {
        std::fs::remove_dir_all(&stage).with_context(|| format!("removing {}", stage.display()))?;
    }
    std::fs::create_dir_all(&stage)?;
    let mount = dir.join(format!("mount-{}", std::process::id()));
    std::fs::create_dir_all(&mount)?;
    run(Command::new(HDIUTIL)
        .args([
            "attach",
            "-nobrowse",
            "-readonly",
            "-noautoopen",
            "-quiet",
            "-mountpoint",
        ])
        .arg(&mount)
        .arg(dmg))
    .context("mounting the DMG")?;
    let app = stage.join(APP_NAME);
    let copied = run(Command::new(DITTO).arg(mount.join(APP_NAME)).arg(&app));
    detach(&mount);
    copied.context("copying nursery.app out of the DMG")?;
    verify(&app, release.build, true)?;
    Ok(Staged {
        build: release.build,
        version: release.version.clone(),
        app,
    })
}

fn detach(mount: &Path) {
    let quiet = run(Command::new(HDIUTIL).args(["detach", "-quiet"]).arg(mount));
    if quiet.is_err()
        && let Err(e) = run(Command::new(HDIUTIL)
            .args(["detach", "-force", "-quiet"])
            .arg(mount))
    {
        log(format!("could not detach {}: {e:#}", mount.display()));
        return;
    }
    let _ = std::fs::remove_dir(mount);
}

/// Mount points and partial downloads a check that was cut short (nursery
/// quit) left behind.
fn clean_leftovers(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let path = entry.path();
        if name.starts_with("mount-") {
            // Unmounted already: detach fails and only the empty directory
            // is removed.
            let _ = run(Command::new(HDIUTIL)
                .args(["detach", "-force", "-quiet"])
                .arg(&path));
            let _ = std::fs::remove_dir(&path);
        } else if name.ends_with(".part") {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// Removes the DMGs and staged apps of other versions than `release`.
fn remove_other_versions(dir: &Path, release: &Release) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name == release.asset.as_str() || name == release.version.as_str() {
            continue;
        }
        let path = entry.path();
        if name.starts_with("nursery-") && name.ends_with(".dmg") {
            let _ = std::fs::remove_file(&path);
        } else if name.starts_with("0.1.") && path.is_dir() {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
}

/// Checks that `app` is nursery build `build` signed by the release team:
/// a valid, strict signature of the whole bundle, the team and identifier,
/// and, with `gatekeeper`, that Gatekeeper accepts it as notarized.
pub fn verify(app: &Path, build: u64, gatekeeper: bool) -> Result<()> {
    run(Command::new(CODESIGN)
        .args(["--verify", "--deep", "--strict"])
        .arg(app))
    .context("codesign --verify")?;
    let out = run(Command::new(CODESIGN).arg("-dv").arg(app)).context("codesign -dv")?;
    // codesign -d writes to stderr.
    let details = String::from_utf8_lossy(&out.stderr);
    check_signature_details(&details)?;
    if gatekeeper {
        let out = run(Command::new(SPCTL)
            .args(["-a", "-t", "exec", "-vv"])
            .arg(app))
        .context("Gatekeeper (spctl) rejects it")?;
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stderr),
            String::from_utf8_lossy(&out.stdout)
        );
        ensure!(
            text.lines()
                .any(|l| l.trim() == "source=Notarized Developer ID"),
            "Gatekeeper does not report it as notarized: {}",
            text.trim()
        );
    }
    let actual = bundle_build(app)?;
    ensure!(
        actual == build,
        "its CFBundleVersion is {actual}, not {build}"
    );
    Ok(())
}

/// Checks `codesign -dv` output: signed by [`TEAM_ID`] as [`BUNDLE_ID`].
pub fn check_signature_details(details: &str) -> Result<()> {
    let field = |key: &str| {
        details
            .lines()
            .find_map(|l| l.strip_prefix(key)?.strip_prefix('='))
            .map(str::trim)
    };
    let team = field("TeamIdentifier");
    ensure!(
        team == Some(TEAM_ID),
        "signed by team {}, not {TEAM_ID}",
        team.unwrap_or("(none)")
    );
    let id = field("Identifier");
    ensure!(
        id == Some(BUNDLE_ID),
        "signing identifier {}, not {BUNDLE_ID}",
        id.unwrap_or("(none)")
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// Installing

/// Replaces the bundle at `bundle` with the staged update: copies it into
/// the bundle's directory, verifies the copy (signature, team and build;
/// Gatekeeper accepted the staged app already) and swaps it in
/// ([`swap`]). The running bundle is unchanged when this fails.
pub fn install(bundle: &Path, staged: &Staged) -> Result<()> {
    let dir = bundle
        .parent()
        .with_context(|| format!("{} has no parent directory", bundle.display()))?;
    let incoming = dir.join(format!(".nursery-update-{}.app", std::process::id()));
    if incoming.exists() {
        std::fs::remove_dir_all(&incoming)
            .with_context(|| format!("removing {}", incoming.display()))?;
    }
    // Fails without prompting when the directory is not writable (e.g.
    // /Applications owned by another user).
    if let Err(e) = std::fs::create_dir(&incoming) {
        if e.kind() == std::io::ErrorKind::PermissionDenied {
            bail!(
                "cannot write to {} (permission denied); update as a user who can write there, or install the new DMG by hand",
                dir.display()
            );
        }
        return Err(anyhow!(e).context(format!("creating {}", incoming.display())));
    }
    let result = run(Command::new(DITTO).arg(&staged.app).arg(&incoming))
        .with_context(|| format!("copying the update into {}", dir.display()))
        .and_then(|_| verify(&incoming, staged.build, false))
        .and_then(|()| swap(bundle, &incoming));
    if result.is_err() && incoming.exists() {
        let _ = std::fs::remove_dir_all(&incoming);
    }
    result
}

/// Puts `incoming` (in the same directory) in the place of `bundle`: moves
/// the old bundle aside, moves `incoming` into place and removes the old
/// one. When moving `incoming` fails, the old bundle is moved back.
pub fn swap(bundle: &Path, incoming: &Path) -> Result<()> {
    let name = bundle
        .file_name()
        .with_context(|| format!("{} has no file name", bundle.display()))?;
    let old = bundle.with_file_name(format!(
        ".{}.old-{}",
        name.to_string_lossy(),
        std::process::id()
    ));
    if old.exists() {
        std::fs::remove_dir_all(&old).with_context(|| format!("removing {}", old.display()))?;
    }
    std::fs::rename(bundle, &old).with_context(|| format!("moving {} aside", bundle.display()))?;
    if let Err(e) = std::fs::rename(incoming, bundle) {
        let e = anyhow!(e).context(format!("moving the update to {}", bundle.display()));
        return match std::fs::rename(&old, bundle) {
            Ok(()) => Err(e),
            Err(r) => Err(e.context(format!(
                "and restoring the old bundle from {} failed: {r}",
                old.display()
            ))),
        };
    }
    if let Err(e) = std::fs::remove_dir_all(&old) {
        log(format!("could not remove {}: {e}", old.display()));
    }
    Ok(())
}

/// Opens a new instance of `bundle` (`open -n`). It gets the `HOME` and
/// `NURSERY_BABYSIT` this process has, so a copy started with its own
/// settings keeps them.
pub fn relaunch(bundle: &Path) -> Result<()> {
    let mut cmd = Command::new(OPEN);
    cmd.arg("-n");
    for var in ["HOME", "NURSERY_BABYSIT"] {
        if let Some(value) = std::env::var_os(var) {
            let mut arg = std::ffi::OsString::from(format!("{var}="));
            arg.push(value);
            cmd.arg("--env").arg(arg);
        }
    }
    run(cmd.arg(bundle)).context("open -n")?;
    Ok(())
}

// ---------------------------------------------------------------------------
// `nursery update`

/// The bundle `nursery update` acts on: `explicit` (`--app`), else the
/// bundle the running executable is in, else the first of `candidates`
/// (`/Applications/nursery.app`, `~/Applications/nursery.app`) that exists.
pub fn find_app(
    explicit: Option<&Path>,
    running: Option<PathBuf>,
    candidates: &[PathBuf],
) -> Result<PathBuf> {
    if let Some(app) = explicit {
        ensure!(
            app.join("Contents/Info.plist").is_file(),
            "{} is not an app bundle",
            app.display()
        );
        return Ok(app.to_path_buf());
    }
    if let Some(app) = running {
        return Ok(app);
    }
    candidates
        .iter()
        .find(|c| c.join("Contents/Info.plist").is_file())
        .cloned()
        .with_context(|| {
            let tried: Vec<_> = candidates.iter().map(|c| c.display().to_string()).collect();
            format!(
                "no nursery.app found (tried {}); use --app",
                tried.join(", ")
            )
        })
}

/// The default places of nursery.app, in order.
fn app_candidates() -> Vec<PathBuf> {
    let mut out = vec![PathBuf::from("/Applications/nursery.app")];
    if let Some(home) = std::env::var_os("HOME") {
        out.push(PathBuf::from(home).join("Applications/nursery.app"));
    }
    out
}

/// Pids (other than this process) whose executable is exactly `exe`, from
/// `ps -axww -o pid=,comm=` output.
pub fn pids_running(ps: &str, exe: &Path, own: u32) -> Vec<u32> {
    let exe = exe.to_string_lossy();
    ps.lines()
        .filter_map(|l| {
            let (pid, comm) = l.trim_start().split_once(' ')?;
            let pid: u32 = pid.parse().ok()?;
            (comm.trim() == exe && pid != own).then_some(pid)
        })
        .collect()
}

fn running_instances(app: &Path) -> Result<Vec<u32>> {
    let out = run(Command::new("/bin/ps").args(["-axww", "-o", "pid=,comm="]))?;
    let exe = app.canonicalize().unwrap_or_else(|_| app.to_path_buf());
    Ok(pids_running(
        &String::from_utf8_lossy(&out.stdout),
        &exe.join("Contents/MacOS/nursery"),
        std::process::id(),
    ))
}

/// SIGTERM to `pid`; waits up to 5 s for it to end. True when it ended.
fn terminate(pid: u32) -> bool {
    let alive = || {
        Command::new("/bin/kill")
            .args(["-0", &pid.to_string()])
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    };
    let _ = run(Command::new("/bin/kill").args(["-TERM", &pid.to_string()]));
    for _ in 0..50 {
        if !alive() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    !alive()
}

/// `nursery update [--check] [--app PATH] [--no-restart] [--json]`. Exit
/// status: 0 up to date (or updated), 1 an update is available (`--check`),
/// 2 an error.
pub fn cli(check_only: bool, app: Option<&Path>, no_restart: bool, json: bool) -> u8 {
    let say = |line: &str| {
        if !json {
            println!("{line}");
        }
    };
    let result = cli_run(check_only, app, no_restart, &say);
    match result {
        Ok((code, report)) => {
            if json {
                println!("{}", serde_json::to_string_pretty(&report).expect("json"));
            }
            code
        }
        Err(e) => {
            if json {
                println!("{}", serde_json::json!({ "error": format!("{e:#}") }));
            } else {
                eprintln!("nursery update: {e:#}");
            }
            2
        }
    }
}

fn cli_run(
    check_only: bool,
    app: Option<&Path>,
    no_restart: bool,
    say: &dyn Fn(&str),
) -> Result<(u8, serde_json::Value)> {
    let running = std::env::current_exe()
        .ok()
        .and_then(|e| e.canonicalize().ok())
        .and_then(|e| bundle_of_executable(&e));
    let app = find_app(app, running, &app_candidates())?;
    let installed = bundle_build(&app)?;
    say(&format!("Installed: {} (0.1.{installed})", app.display()));
    let latest = fetch_latest()?.context("the latest release has no arm64 DMG")?;
    say(&format!("Latest release: {}", latest.version));
    let mut report = serde_json::json!({
        "app": app,
        "installed": format!("0.1.{installed}"),
        "installed_build": installed,
        "latest": latest.version,
        "latest_build": latest.build,
        "update_available": is_update(installed, &latest),
    });
    if !is_update(installed, &latest) {
        say("Up to date.");
        return Ok((0, report));
    }
    if check_only {
        say(&format!("Update available: {}", latest.version));
        return Ok((1, report));
    }
    let staged = prepare(&latest, &cache_dir(), say).map_err(Failure::into_error)?;
    let pids = running_instances(&app)?;
    say(&format!("Installing into {}", app.display()));
    install(&app, &staged)?;
    say(&format!("Installed {}", staged.version));
    report["updated"] = true.into();
    report["stopped"] = serde_json::json!([]);
    report["relaunched"] = false.into();
    if pids.is_empty() {
        say("It was not running.");
    } else if no_restart {
        say("It is running; it uses the update from its next start (--no-restart).");
    } else {
        for pid in &pids {
            say(&format!("Quitting the running nursery (pid {pid})"));
            ensure!(terminate(*pid), "pid {pid} did not quit within 5 s");
            report["stopped"]
                .as_array_mut()
                .expect("array")
                .push((*pid).into());
        }
        relaunch(&app)?;
        report["relaunched"] = true.into();
        say(&format!("Reopened {}", app.display()));
    }
    Ok((0, report))
}

// ---------------------------------------------------------------------------

/// Fetches `url` with curl (HTTPS only, redirects followed), into `out` or
/// returned.
fn curl(url: &str, out: Option<&Path>, max_time: Duration) -> Result<Vec<u8>> {
    let mut cmd = Command::new(CURL);
    cmd.args([
        "--fail",
        "--silent",
        "--show-error",
        "--location",
        "--proto",
        "=https",
        "--proto-redir",
        "=https",
        "--connect-timeout",
        "20",
        "--max-time",
    ])
    .arg(max_time.as_secs().to_string())
    .args([
        "--header",
        "Accept: application/vnd.github+json",
        "--header",
        "X-GitHub-Api-Version: 2022-11-28",
        "--user-agent",
    ])
    .arg(format!("nursery/{}", env!("CARGO_PKG_VERSION")));
    if let Some(out) = out {
        cmd.arg("--output").arg(out);
    }
    let output = run(cmd.arg(url)).with_context(|| format!("GET {url}"))?;
    Ok(output.stdout)
}

/// Runs `cmd` to the end; an error (with its stderr) unless it succeeds.
fn run(cmd: &mut Command) -> Result<Output> {
    let program = cmd.get_program().to_string_lossy().into_owned();
    let out = cmd
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("running {program}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!("{program} failed ({}): {}", out.status, stderr.trim());
    }
    Ok(out)
}

fn log(message: impl AsRef<str>) {
    eprintln!("nursery: update: {}", message.as_ref());
}

#[cfg(test)]
mod tests;
