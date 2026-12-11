# nursery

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

Download `nursery-<version>-arm64.dmg` from the latest
[GitHub Release](https://github.com/yusukeshib/nursery/releases/latest)
(Apple silicon, macOS 13 or later), open it and drag nursery to
Applications. The app is signed with a Developer ID and notarized by Apple.

## Build and run

Rust 1.100.0 is pinned in `rust-toolchain.toml` (gpui-macros 0.3.0 needs it).

```sh
# Once after cloning (stages patched dependencies):
scripts/patch-deps.sh

cargo run --release -p nursery

# Or open a session right away:
cargo run --release -p nursery -- --host ts://yusuke-t4-3 --session 084946d1
```

`--host` takes what babysit takes: `local` (default), an SSH destination, or
`ts://<name>`. The `babysit` binary comes from `$PATH`, or from
`NURSERY_BABYSIT`. Settings live in `~/.config/nursery` (`state.json` for the
filter, collapsed hosts, the sessions' color tags and the session opened last, which reopens at the
next start unless `--session` is given; `window.json` for the window's
position and size, the sidebar's width and the text size (⌘+ / ⌘-); `ui.json` for a custom UI
definition).

To open nursery like any Mac app (double-click, Dock, Spotlight), build and
install the bundle:

```sh
scripts/bundle.sh --install   # -> ~/Applications/nursery.app
```

Started this way the app gets launchd's minimal `PATH`. When `babysit` is not
on it and `NURSERY_BABYSIT` is unset, nursery takes `PATH` from your login
shell (`$SHELL -l -i`), as a terminal would have it.

## Releases

Every push to `main` publishes a release (`.github/workflows/release.yml`,
on an arm64 macOS runner):

- Version `0.1.<N>`, N = the number of commits on `main`
  (`git rev-list --count HEAD`); tag `v0.1.<N>`. The app's
  `CFBundleShortVersionString` is `0.1.<N>` and `CFBundleVersion` is `N`;
  `Cargo.toml` keeps its version. When the tag exists already, the run
  publishes nothing, so re-runs are safe.
- `scripts/release.sh` builds the release, bundles `nursery.app`, signs it
  with the Developer ID Application identity (team `4TZUUASNPN`, hardened
  runtime, no entitlements), packs it into a DMG with an `/Applications`
  link, signs the DMG, notarizes it with `notarytool`, staples the ticket
  to the DMG and checks both with `spctl`. The workflow then creates the
  GitHub Release with the DMG attached.
- Pull requests that change the release tooling build an unsigned DMG in
  CI to check the macOS build and packaging.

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
`APPLE_APP_PASSWORD` (an app-specific password) and `APPLE_TEAM_ID`.

Locally, `scripts/release.sh --unsigned` builds
`target/release/dist/nursery-<version>-arm64-unsigned.dmg` (ad-hoc app,
unsigned DMG, not notarized) to check packaging; the same environment
variables make a signed release (see the header of `scripts/release.sh`).

## Development

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

The core integration test (`crates/nursery-core/tests/session.rs`) runs a
fake pi RPC server (`tests/fake_pi.py`, needs `python3`) under local babysit
and covers open, sync from `get_messages`, and resume by offset after the
connection drops mid-line. Without `babysit` on `PATH` it is skipped, unless
`NURSERY_REQUIRE_BABYSIT` is set (as in CI).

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
  or send global input. Example:

  ```sh
  cargo build -p nursery --features driver
  printf 'wait 8000\nscreenshot /tmp/shot.png\nquit\n' |
    GPUI_KIT_DRIVER=stdin ./target/debug/nursery --host ts://H --session ID
  ```
