# babysit

A native Mac app (Rust + [GPUI](https://github.com/zed-industries/gpui)) for
watching and steering coding agents: every [babysit](https://github.com/yusukeshib/babysit)
session on every host (this Mac, SSH, tailnet), with full control of `pi
--mode rpc` sessions it starts and read-only views of everything else
(subagents, processes).

- [docs/design.md](docs/design.md): design principles, layout and colors.
- [docs/architecture.md](docs/architecture.md): engine, protocol, sessions
  and the decisions behind them.
- [docs/ui-definition.md](docs/ui-definition.md): the JSON UI definition
  agents can edit.

## Install

Download `babysit-app-<version>-arm64.dmg` from the latest
[GitHub Release](https://github.com/yusukeshib/babysit-app/releases/latest)
(Apple silicon, macOS 13 or later), open it and drag babysit to
Applications. The app is signed with a Developer ID and notarized by Apple.

## Keys

The default UI definition binds these (a custom `ui.json` can change
them; see [docs/ui-definition.md](docs/ui-definition.md)):

| Key | Does |
|---|---|
| ⌘N | New Session… |
| ⌘F | Focus the sidebar's Filter |
| ⌘[ or ⌘← | Back: the session shown before, as in a browser |
| ⌘] or ⌘→ | Forward |
| ⌘↑ / ⌘↓ | The session above / below in the sidebar |
| ⌘. or Esc | Interrupt the run (Esc in the composer) |
| ⌥↑ | Put queued messages back in the composer |
| ⌘+ / ⌘- / ⌘0 | Text size |

In a text field that has text, ⌘←, ⌘→, ⌘↑ and ⌘↓ move the caret as
usual (line start and end, start and end of the text); in an empty one,
or with focus outside text fields, they navigate. ⌘[ and ⌘] always go
back and forward. The Back and Forward buttons at the left of the
session header do the same. The history is the window's, in memory
(the last 100 sessions shown); sessions that no longer exist are
skipped.

## Updates

Only the app bundle updates itself: when the app runs as
`<X>.app/Contents/MacOS/babysit-app` with a numeric `CFBundleVersion` (a
release build). `cargo run`, a local `scripts/bundle.sh` build (its
`CFBundleVersion` is the Cargo version) and a translocated copy never
check.

- **Check**: 15 s after launch and then every 30 minutes (releases are
  cut on every merge), the app asks the GitHub API (unauthenticated) for
  the `releases/latest` of `yusukeshib/babysit-app`. It also checks when the
  window becomes active and the last successful check is 30 minutes old
  or older (for example after the Mac slept), at most once every 5
  minutes. Drafts, prereleases and tags other than `v0.1.<N>` are
  ignored; N is compared with the running bundle's `CFBundleVersion`.
  When offline or rate limited it retries quietly after 15 minutes, then
  every 30 minutes. That stays well below GitHub's limit of 60
  unauthenticated requests an hour per IP.
- **Download and verify**: a newer release's `babysit-app-0.1.<N>-arm64.dmg`
  is downloaded in the background into `~/Library/Caches/babysit-app/updates`
  (size and SHA-256 from the API checked), mounted read-only
  (`hdiutil attach -nobrowse -readonly`), and `babysit.app` is copied out
  and checked: `codesign --verify --deep --strict`, signing team
  `4TZUUASNPN` and identifier `dev.yusukeshib.babysit` (`codesign -dv`),
  Gatekeeper accepts it as notarized (`spctl -a -t exec`), and its
  `CFBundleVersion` is N. A build that fails any check is deleted and never
  offered (Check for Updates… then says why). A download that fails or is
  cut short, or a copy that fails, is retried at the next check. Several
  babysit-app processes (the app, `babysit-app update`) share the directory: each
  downloads into a file of its own, and staging, removing other versions
  and installing take turns under a lock on its `.lock` file.
- **Check now**: babysit > Check for Updates… checks at once instead of
  waiting for the next check. A newer release is downloaded, verified and
  offered as below; otherwise a toast says "babysit 0.1.N is up to date",
  or why the check failed. The item is disabled while a check runs, and
  always in builds that do not update themselves (not a release app
  bundle: `cargo run`, a local `scripts/bundle.sh` build, a translocated
  copy).
- **Apply**: a verified update shows a toast at the top center of the
  window, "babysit 0.1.N is ready" with Restart to Update, and the app
  menu gets babysit > Restart to Update (0.1.N)…. The toast stays until it
  is applied or closed (✕); closing it hides it for that version until a
  newer one is ready, the app restarts or Check for Updates… finds it
  again, while the menu item stays. While it installs the toast says so
  and the menu item reads Installing Update…, disabled; a failed install
  shows its error in the toast (shown again if it was closed), and the
  toast's button or the menu item retries. A newer version that became
  ready during the install is offered instead of the error. When the
  staged update is gone (the cache was cleared, or another app process
  replaced it), the app stages it again and offers it anew. The app never
  restarts on its own. The click copies the update next to the running
  bundle, checks its signature again and swaps the two bundles in one
  step (on APFS; elsewhere it moves the old bundle aside, moves the new
  one into place and puts the old one back when that fails) and removes
  the old one; the notice says why a step failed. Then it opens the new
  bundle with `open -n` (passing on `HOME`, `BABYSIT_APP_BABYSIT` and the
  `--ui` it was started with) and quits.

The same updater runs from the command line:

```sh
babysit-app update --check   # installed and latest version; exit 0 up to date, 1 update available
babysit-app update           # download, verify, replace the bundle; quit and reopen it if it runs
babysit-app update --app ~/Applications/babysit.app --no-restart --json
```

The bundle is `--app`, else the one the `babysit-app` executable runs from,
else `/Applications/babysit.app`, else `~/Applications/babysit.app`. The
download, checks and swap are the app's. The bundle's directory must be
writable by the user running it (no password prompt); otherwise it says so
and changes nothing. When that bundle is running
(a process whose executable is exactly its `Contents/MacOS/babysit-app`),
`babysit-app update` sends it SIGTERM, which the app takes as Quit (it stops
its attach processes), waits up to 5 s and reopens it with `open`
(without the arguments it was started with); `--no-restart` leaves it
running (it uses the update from its next start). `--json` prints one
JSON object. Errors exit with 2.

## Build and run

Rust 1.100.0 is pinned in `rust-toolchain.toml` (gpui-macros 0.3.0 needs it).

```sh
# Once after cloning (stages patched dependencies):
scripts/patch-deps.sh

cargo run --release -p babysit-app

# Or open a session right away:
cargo run --release -p babysit-app -- --host ts://yusuke-t4-3 --session 084946d1
```

`--host` takes what babysit takes: `local` (default), an SSH destination, or
`ts://<name>`. The `babysit` binary comes from `$PATH`, or from
`BABYSIT_APP_BABYSIT`. Settings live in `~/.config/babysit-app` (`state.json` for the
filter, collapsed hosts, the sessions' color tags and the session opened last, which reopens at the
next start unless `--session` is given; `window.json` for the window's
position and size, the sidebar's width and the text size (⌘+ / ⌘-); `ui.json` for a custom UI
definition).

To open the app like any Mac app (double-click, Dock, Spotlight), build and
install the bundle:

```sh
scripts/bundle.sh --install   # -> ~/Applications/babysit.app
```

Started this way the app gets launchd's minimal `PATH`. When `babysit` is not
on it and `BABYSIT_APP_BABYSIT` is unset, the app takes `PATH` from your login
shell (`$SHELL -l -i`), as a terminal would have it.

### iOS (preview)

The same window runs on iPhone and iPad. It reaches only babysit hosts on
your tailnet (`ts://<name>`, `babysit serve`), through the Tailscale app;
there is no `local` host and nothing is started on the device. It needs
Xcode (`DEVELOPER_DIR=/Applications/Xcode.app/Contents/Developer` when
`xcode-select` points at the Command Line Tools) and the iOS targets of the
pinned toolchain (`rustup target add aarch64-apple-ios aarch64-apple-ios-sim`).

```sh
scripts/ios-bundle.sh sim     # -> target/ios/sim/babysit.app
xcrun simctl install booted target/ios/sim/babysit.app
xcrun simctl launch booted dev.yusukeshib.babysit.ios

# A device: an Apple Development identity and a provisioning profile for
# dev.yusukeshib.babysit.ios that lists the device.
scripts/ios-bundle.sh device "Apple Development: …" path/to/profile.mobileprovision
xcrun devicectl device install app --device <id> target/ios/device/babysit.app

# TestFlight: an Apple Distribution identity and an App Store profile for
# dev.yusukeshib.babysit.ios; every upload gets a new build number (BUILD,
# default the UTC time).
scripts/ios-bundle.sh appstore "Apple Distribution: …" path/to/appstore.mobileprovision
xcrun altool --upload-app -t ios -f target/ios/babysit.ipa \
  --apiKey KEY_ID --apiIssuer ISSUER_ID   # key in ~/.appstoreconnect/private_keys/
```

The app icon is `ios/Assets.xcassets` (compiled with `actool` for every kind).

CI (`.github/workflows/ios.yml`, macOS) runs clippy for `aarch64-apple-ios` and builds the simulator bundle when the app's sources change.

The simulator uses this Mac's network, so the Mac's Tailscale reaches the
hosts. At first the app has no host: add one with + > Hosts…, as
`ts://<name>` or `<name>`. One host is enough: the others it knows are
found through it. On an iPhone the list and a session take turns (the back
button or the edge swipe returns to the list). The iOS app is a limited
edition: it has no Rename, Stop, color tags or interrupt. Back in the foreground, the
app connects again at once. The fonts embedded for iOS (`ios/fonts`) are Noto Sans and
Noto Sans Mono, under the SIL Open Font License.

### babysit:// links

The bundle registers the app as the handler of the `babysit` URL scheme.
`babysit://open?host=<host>&session=<id>` (both values percent-encoded; `host`
is `local`, an SSH destination or `ts://<name>` and defaults to `local`) opens
that session in the window, as a click on its row does, and brings the app to
the front. It works whether the app is running or the link starts it. The
babysit pi extension's widget rows link to these URLs, so clicking a running
session in pi opens it in the app. Such a link clicked inside the app (in the
status line or a tool block's header) opens its session in that window
directly.

`local` names the machine that made the link. A link clicked in the view of
a session on another host (a pi session on `ts://yusuke-t4` names the
sessions it starts there `local`) opens the session on that host; a link
from outside the app keeps `local` as this Mac. A link naming this Mac's own
tailnet host (`ts://<name>`, as `babysit tailnet status --json` reports its
node `babysit-<name>`) opens the local session. A link opens its session
whether or not the filter or a closed host section hides its row; when the
host lists no such session, a notice says it was not found.

Links with another action or without a
`session` are ignored with a warning on stderr. Try one with
`open 'babysit://open?host=local&session=<id>'`.

## Releases

Every push to `main` publishes a release once its CI run succeeds
(`.github/workflows/release.yml`, started by the CI workflow's completion,
on an arm64 macOS runner); a commit that fails CI is never published, as
installed apps offer every release as an update:

- Version `0.1.<N>`, N = the number of commits on `main`
  (`git rev-list --count HEAD`); tag `v0.1.<N>`. The app's
  `CFBundleShortVersionString` is `0.1.<N>` and `CFBundleVersion` is `N`;
  `Cargo.toml` keeps its version. When the tag exists already, the run
  publishes nothing, so re-runs are safe. The release is built from the
  commit CI checked; when CI runs finish out of order, an older release
  published after a newer one is not marked as the latest.
- `scripts/release.sh` builds the release, bundles `babysit.app`, signs it
  with the Developer ID Application identity (team `4TZUUASNPN`, hardened
  runtime, no entitlements), packs it into a DMG with an `/Applications`
  link, signs the DMG, notarizes it with `notarytool`, staples the ticket
  to the DMG and checks both with `spctl`. The workflow then creates the
  GitHub Release with the DMG attached.
- Pull requests that change the release tooling or what the macOS build
  depends on (`scripts/patch-deps.sh`, `patches/`, the Cargo manifests,
  `Cargo.lock`, `rust-toolchain.toml`) build an unsigned DMG in CI to
  check the macOS build and packaging; so does a manual run of the
  workflow.

Repository secrets the workflow needs (without them the run fails at its
"Signing secrets" step and publishes nothing):

| Secret | Value |
| --- | --- |
| `MACOS_CERTIFICATE` | base64 of the Developer ID Application `.p12` (certificate and private key) |
| `MACOS_CERTIFICATE_PASSWORD` | the `.p12` password |
| `APPLE_API_KEY` | base64 of an App Store Connect API key (`AuthKey_….p8`) |
| `APPLE_API_KEY_ID` | that key's ID |
| `APPLE_API_ISSUER_ID` | the issuer ID of the App Store Connect team |

Instead of the API key, notarization can use an Apple ID: `APPLE_ID`,
`APPLE_APP_PASSWORD` (an app-specific password) and `APPLE_TEAM_ID`,
stored as a `notarytool` profile in a temporary keychain.

Locally, `scripts/release.sh --unsigned` builds
`target/release/dist/babysit-app-<version>-arm64-unsigned.dmg` (ad-hoc app,
unsigned DMG, not notarized) to check packaging; the same environment
variables make a signed release (see the header of `scripts/release.sh`).

## Development

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

The core integration test (`crates/babysit-app-core/tests/session.rs`) runs a
fake pi RPC server (`tests/fake_pi.py`, needs `python3`) under local babysit
and covers open, sync from `get_messages`, and resume by offset after the
connection drops mid-line. Without `babysit` on `PATH` it is skipped, unless
`BABYSIT_APP_REQUIRE_BABYSIT` is set (as in CI).

CI (GitHub Actions, ubuntu): fmt, clippy, core tests (with babysit installed),
and the app tests with GPUI's Linux system libraries. Releases: see above.

### GPUI and GPUI Kit

- `gpui` / `gpui_platform` 0.3.0 from crates.io (through GPUI Kit's facade).
- GPUI Kit (longbridge/gpui-kit) is pinned to upstream `main`
  `38686fcff7d9c1224bfe327c2cf4c4c9d9bd337f`, with one crate patched:
  upstream's `crates/component-macros/Cargo.toml` declares the dev-dependency
  `gpui = { workspace = true, default-features = false }`, which current Cargo
  rejects (`default-features = false` cannot override the workspace's
  `default-features`), so Cargo cannot load that crate from the git source.
  `patches/gpui-component-macros.patch` makes its manifest standalone;
  `scripts/patch-deps.sh` downloads the pinned revision, applies the patch
  into `patches/gpui-component-macros/` (gitignored), and the workspace
  `Cargo.toml` points `[patch."https://github.com/longbridge/gpui-kit"]` at
  it. **Run `scripts/patch-deps.sh` once after cloning and after changing the
  rev** (CI runs it). Drop the patch once upstream fixes the manifest.
- The app enables GPUI Kit's `test-support` feature: `ui render` needs its
  headless renderer.
- Optional `driver` feature: GPUI Kit's in-process driver for scripted checks
  of the real window (debug builds, `GPUI_KIT_DRIVER=stdin` or
  `socket:<path>`; see GPUI Kit's `docs/DRIVER.md`). It does not take focus
  or send global input. With the feature, `BABYSIT_APP_DRIVER_UPDATE=<N>`
  offers a fake update 0.1.N at launch, so the update toast and the app
  menu's update items can be checked; its staged app does not exist, so
  Restart to Update fails without installing anything. Check for Updates…
  is enabled then and answers after a second with what
  `BABYSIT_APP_DRIVER_UPDATE_CHECK` says: `up_to_date` (the default),
  `failed`, or a build number to offer (`BABYSIT_APP_DRIVER_UPDATE=0` offers
  nothing at launch); the driver cannot open native menus, so
  `BABYSIT_APP_DRIVER_CHECK_NOW=1` runs Check for Updates… two seconds after
  launch. Example:

  ```sh
  cargo build -p babysit-app --features driver
  printf 'wait 8000\nscreenshot /tmp/shot.png\nquit\n' |
    GPUI_KIT_DRIVER=stdin ./target/debug/babysit-app --host ts://H --session ID
  ```
