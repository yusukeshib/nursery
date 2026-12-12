use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::*;

/// GitHub's `releases/latest` for v0.1.26, as recorded.
const LATEST: &str = include_str!("releases-latest.json");

fn latest() -> Value {
    serde_json::from_str(LATEST).unwrap()
}

fn newer(json: &Value, than: u64) -> Option<Release> {
    newer_release(json.to_string().as_bytes(), than).unwrap()
}

#[test]
fn tag_build_reads_n_of_v0_1_n() {
    assert_eq!(tag_build("v0.1.26"), Some(26));
    assert_eq!(tag_build("v0.1.0"), Some(0));
    assert_eq!(tag_build("v0.1."), None);
    assert_eq!(tag_build("v0.2.3"), None);
    assert_eq!(tag_build("0.1.3"), None);
    assert_eq!(tag_build("v0.1.3-rc1"), None);
    assert_eq!(tag_build("v0.1.+3"), None);
}

#[test]
fn a_newer_release_selects_its_arm64_dmg() {
    let r = newer_release(LATEST.as_bytes(), 25).unwrap().unwrap();
    assert_eq!(
        r,
        Release {
            build: 26,
            version: "0.1.26".into(),
            asset: "nursery-0.1.26-arm64.dmg".into(),
            url: "https://github.com/yusukeshib/nursery/releases/download/v0.1.26/nursery-0.1.26-arm64.dmg".into(),
            size: 14105011,
            sha256: Some("fd0f9507f42131788dea111ab32d01ab35a0527164d0254aadb3b846f94a151a".into()),
        }
    );
    // Compared as numbers, not strings.
    assert!(newer_release(LATEST.as_bytes(), 3).unwrap().is_some());
}

#[test]
fn the_same_or_an_older_release_is_no_update() {
    assert_eq!(newer_release(LATEST.as_bytes(), 26).unwrap(), None);
    assert_eq!(newer_release(LATEST.as_bytes(), 100).unwrap(), None);
}

#[test]
fn drafts_prereleases_and_other_tags_are_ignored() {
    let mut j = latest();
    j["draft"] = json!(true);
    assert_eq!(newer(&j, 1), None);
    let mut j = latest();
    j["prerelease"] = json!(true);
    assert_eq!(newer(&j, 1), None);
    let mut j = latest();
    j["tag_name"] = json!("nightly");
    assert_eq!(newer(&j, 1), None);
}

#[test]
fn only_the_uploaded_dmg_of_that_version_is_taken() {
    let mut j = latest();
    let dmg = j["assets"][0].clone();
    // Another version's DMG, other files, a DMG still uploading.
    let mut other = dmg.clone();
    other["name"] = json!("nursery-0.1.25-arm64.dmg");
    let mut unsigned = dmg.clone();
    unsigned["name"] = json!("nursery-0.1.26-arm64-unsigned.dmg");
    j["assets"] = json!([other, unsigned]);
    assert_eq!(newer(&j, 1), None);
    let mut uploading = dmg.clone();
    uploading["state"] = json!("open");
    j["assets"] = json!([uploading]);
    assert_eq!(newer(&j, 1), None);
    // The DMG among other assets; no digest.
    let mut plain = dmg.clone();
    plain.as_object_mut().unwrap().remove("digest");
    j["assets"] = json!([other, plain]);
    let r = newer(&j, 1).unwrap();
    assert_eq!(r.asset, "nursery-0.1.26-arm64.dmg");
    assert_eq!(r.sha256, None);
}

#[test]
fn up_to_date_or_available() {
    let latest = latest_release(LATEST.as_bytes()).unwrap().unwrap();
    assert_eq!(latest.build, 26);
    assert!(is_update(1, &latest));
    assert!(is_update(25, &latest));
    assert!(!is_update(26, &latest));
    assert!(!is_update(27, &latest));
}

#[test]
fn find_app_prefers_app_then_running_then_candidates() {
    let dir = TempDir::new("find");
    let explicit = dir.path().join("x.app");
    let user = dir.path().join("user/nursery.app");
    let system = dir.path().join("system/nursery.app");
    write_app(&explicit, "1", "x");
    write_app(&system, "2", "x");
    let candidates = [user.clone(), system.clone()];
    let running = PathBuf::from("/r/nursery.app");
    assert_eq!(
        find_app(Some(&explicit), Some(running.clone()), &candidates).unwrap(),
        explicit
    );
    assert!(find_app(Some(&dir.path().join("none.app")), None, &candidates).is_err());
    assert_eq!(
        find_app(None, Some(running.clone()), &candidates).unwrap(),
        running
    );
    // The first candidate that exists.
    assert_eq!(find_app(None, None, &candidates).unwrap(), system);
    write_app(&user, "3", "x");
    assert_eq!(find_app(None, None, &candidates).unwrap(), user);
    assert!(find_app(None, None, &[dir.path().join("no.app")]).is_err());
}

#[test]
fn running_pids_match_the_exact_executable() {
    let ps = "    1 /sbin/launchd\n  501 /A/nursery.app/Contents/MacOS/nursery\n  \
              502 /A/nursery.app/Contents/MacOS/nursery-helper\n  503 /B/nursery.app/Contents/MacOS/nursery\n  \
              504 /A/nursery.app/Contents/MacOS/nursery\n  505 /My Apps/nursery.app/Contents/MacOS/nursery\n";
    let exe = Path::new("/A/nursery.app/Contents/MacOS/nursery");
    assert_eq!(pids_running(ps, exe, 999), [501, 504]);
    // Never this process.
    assert_eq!(pids_running(ps, exe, 504), [501]);
    let spaced = Path::new("/My Apps/nursery.app/Contents/MacOS/nursery");
    assert_eq!(pids_running(ps, spaced, 1), [505]);
}

#[test]
fn malformed_json_is_an_error() {
    assert!(newer_release(b"{\"message\": \"API rate limit exceeded\"}", 1).is_err());
    assert!(newer_release(b"<html>", 1).is_err());
}

#[test]
fn info_plist_version() {
    let plist = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
<dict>
  <key>CFBundleShortVersionString</key><string>0.1.26</string>
  <key>CFBundleVersion</key>
    <string> 26 </string>
</dict>
</plist>"#;
    assert_eq!(plist_bundle_version(plist), Some("26"));
    assert_eq!(plist_bundle_version("<dict></dict>"), None);
    assert_eq!(
        plist_bundle_version("<key>CFBundleVersion</key><integer>3</integer>"),
        None
    );
}

#[test]
fn bundle_build_reads_the_info_plist() {
    let dir = TempDir::new("plist");
    let app = dir.path().join("nursery.app");
    write_app(&app, "42", "x");
    assert_eq!(bundle_build(&app).unwrap(), 42);
    // A local build has the Cargo version: not a release build number.
    write_app(&app, "0.1.0", "x");
    assert!(bundle_build(&app).is_err());
    assert!(bundle_build(&dir.path().join("missing.app")).is_err());
}

#[test]
fn bundle_of_executable_needs_an_app_bundle() {
    assert_eq!(
        bundle_of_executable(Path::new(
            "/Applications/nursery.app/Contents/MacOS/nursery"
        )),
        Some(PathBuf::from("/Applications/nursery.app"))
    );
    assert_eq!(
        bundle_of_executable(Path::new("/x/Other.app/Contents/MacOS/nursery")),
        Some(PathBuf::from("/x/Other.app"))
    );
    for exe in [
        "/repo/target/release/nursery",
        "/x/nursery.app/Contents/MacOS/other",
        "/x/nursery.app/Contents/Resources/nursery",
        "/x/nursery/Contents/MacOS/nursery",
        "nursery",
    ] {
        assert_eq!(bundle_of_executable(Path::new(exe)), None, "{exe}");
    }
}

#[test]
fn signature_details_need_the_team_and_identifier() {
    let ok = "Executable=/x/nursery.app/Contents/MacOS/nursery\n\
              Identifier=com.yusukeshib.nursery\n\
              Format=app bundle with Mach-O thin (arm64)\n\
              TeamIdentifier=4TZUUASNPN\n";
    check_signature_details(ok).unwrap();
    let other_team = ok.replace("4TZUUASNPN", "ABCDE12345");
    assert!(check_signature_details(&other_team).is_err());
    // Ad-hoc signatures have no team.
    let ad_hoc = ok.replace("TeamIdentifier=4TZUUASNPN", "TeamIdentifier=not set");
    assert!(check_signature_details(&ad_hoc).is_err());
    let other_id = ok.replace("Identifier=com.yusukeshib.nursery", "Identifier=com.evil");
    assert!(check_signature_details(&other_id).is_err());
}

#[test]
fn swap_replaces_the_bundle() {
    let dir = TempDir::new("swap");
    let bundle = dir.path().join("nursery.app");
    let incoming = dir.path().join(".nursery-update.app");
    write_app(&bundle, "1", "old");
    write_app(&incoming, "2", "new");
    swap(&bundle, &incoming).unwrap();
    assert_eq!(bundle_build(&bundle).unwrap(), 2);
    assert_eq!(binary(&bundle), "new");
    // Only the bundle is left: neither the incoming copy nor the old one.
    assert_eq!(entries(dir.path()), ["nursery.app"]);
}

#[test]
fn a_failed_swap_restores_the_old_bundle() {
    let dir = TempDir::new("restore");
    let bundle = dir.path().join("nursery.app");
    write_app(&bundle, "1", "old");
    // Moving the update into place fails (it is not there): the old bundle
    // is moved back.
    let err = swap(&bundle, &dir.path().join(".missing.app")).unwrap_err();
    assert!(format!("{err:#}").contains("moving the update"), "{err:#}");
    assert_eq!(bundle_build(&bundle).unwrap(), 1);
    assert_eq!(binary(&bundle), "old");
    assert_eq!(entries(dir.path()), ["nursery.app"]);
}

#[test]
fn a_swap_without_the_bundle_changes_nothing() {
    let dir = TempDir::new("nobundle");
    let incoming = dir.path().join(".nursery-update.app");
    write_app(&incoming, "2", "new");
    assert!(swap(&dir.path().join("nursery.app"), &incoming).is_err());
    assert_eq!(entries(dir.path()), [".nursery-update.app"]);
}

#[test]
fn a_leftover_old_bundle_is_replaced() {
    let dir = TempDir::new("leftover");
    let bundle = dir.path().join("nursery.app");
    let incoming = dir.path().join(".nursery-update.app");
    write_app(&bundle, "1", "old");
    write_app(&incoming, "2", "new");
    let leftover = dir
        .path()
        .join(format!(".nursery.app.old-{}", std::process::id()));
    write_app(&leftover, "0", "older");
    swap(&bundle, &incoming).unwrap();
    assert_eq!(binary(&bundle), "new");
    assert_eq!(entries(dir.path()), ["nursery.app"]);
}

// ---------------------------------------------------------------------------

/// A bundle with an Info.plist of build `build` and an "executable" with
/// `text`.
fn write_app(app: &Path, build: &str, text: &str) {
    std::fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
    std::fs::write(
        app.join("Contents/Info.plist"),
        format!(
            "<?xml version=\"1.0\"?>\n<plist version=\"1.0\"><dict>\n\
             <key>CFBundleVersion</key><string>{build}</string>\n</dict></plist>\n"
        ),
    )
    .unwrap();
    std::fs::write(app.join("Contents/MacOS/nursery"), text).unwrap();
}

fn binary(app: &Path) -> String {
    std::fs::read_to_string(app.join("Contents/MacOS/nursery")).unwrap()
}

fn entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// A directory removed when dropped.
struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        static COUNT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "nursery-update-test-{}-{name}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn checks_stay_within_the_github_rate_limit() {
    // Unauthenticated: 60 requests an hour per IP. At worst every check
    // fails (no successful check, so every activation is due): the
    // periodic retries plus one activation check per throttle period.
    let hour = Duration::from_secs(60 * 60);
    let periodic = hour.as_secs() / RETRY.min(INTERVAL).as_secs();
    let activations = hour.as_secs() / ACTIVATION_THROTTLE.as_secs();
    assert!(periodic + activations + 1 < 60);
    // Failed checks back off up to the interval, no further.
    assert_eq!((RETRY * 2).min(INTERVAL), INTERVAL);
    assert_eq!(INTERVAL, Duration::from_secs(30 * 60));
}

#[test]
fn activation_checks_after_the_interval_and_not_more_often_than_the_throttle() {
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
    let ago = |d: Duration| Some(now - d);
    let min = |m: u64| Duration::from_secs(m * 60);
    // Nothing checked yet (the first check failed): due once throttled.
    assert!(activation_due(now, None, None));
    assert!(activation_due(now, None, ago(min(5))));
    assert!(!activation_due(now, None, ago(min(4))));
    // A recent successful check: not due.
    assert!(!activation_due(now, ago(min(29)), ago(min(29))));
    // 30 minutes or more since the last successful check.
    assert!(activation_due(now, ago(min(30)), ago(min(30))));
    assert!(activation_due(now, ago(min(8 * 60)), ago(min(8 * 60))));
    // Old success, but a failed attempt within the throttle: not yet.
    assert!(!activation_due(now, ago(min(45)), ago(min(2))));
    assert!(activation_due(now, ago(min(45)), ago(min(5))));
    // The clock was set back: the times count as just now.
    let later = Some(now + min(60));
    assert!(!activation_due(now, later, later));
}

#[test]
fn wait_for_next_returns_early_only_when_an_activation_is_due() {
    let now = SystemTime::now();
    let long = Duration::from_secs(60);
    // Due: returns at once.
    let (tx, rx) = mpsc::channel();
    tx.send(Request::Activated).unwrap();
    let start = Instant::now();
    assert!(!wait_for_next(&rx, long, None, None));
    assert!(start.elapsed() < Duration::from_secs(5));
    // Not due: the activation is dropped and the wait runs out.
    let short = Duration::from_millis(200);
    tx.send(Request::Activated).unwrap();
    let start = Instant::now();
    assert!(!wait_for_next(&rx, short, Some(now), Some(now)));
    assert!(start.elapsed() >= short);
    assert!(rx.try_recv().is_err());
    // No window any more: still waits.
    drop(tx);
    let start = Instant::now();
    assert!(!wait_for_next(&rx, short, None, None));
    assert!(start.elapsed() >= short);
}

/// Check for Updates… checks at once, even right after a check and
/// before the first periodic one, and says it was asked for.
#[test]
fn check_now_returns_at_once_and_is_manual() {
    let now = SystemTime::now();
    let (checker, rx) = Checker::channel();
    assert!(checker.check_now());
    let start = Instant::now();
    assert!(wait_for_next(
        &rx,
        Duration::from_secs(60),
        Some(now),
        Some(now)
    ));
    assert!(start.elapsed() < Duration::from_secs(5));
    // Before the first check: activations are dropped, a request is not.
    checker.activated();
    checker.check_now();
    let start = Instant::now();
    assert!(wait_for_first(&rx));
    assert!(start.elapsed() < Duration::from_secs(5));
    // The thread is gone: no report will come.
    drop(rx);
    assert!(!checker.check_now());
}
