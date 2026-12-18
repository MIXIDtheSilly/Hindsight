# Installing Hindsight

Hindsight is in beta. Run the installer, then the app walks you through the rest: signing in,
connecting your tools and picking a few settings.

## Install

**Windows**: run `Hindsight-<version>-Windows-Setup.exe`. It installs for your user only (no
admin needed) into `%LOCALAPPDATA%\Hindsight`. The installer isn't signed yet, so Windows
SmartScreen may warn you: click **More info**, then **Run anyway**.

**macOS**: open `Hindsight-<version>-macOS-Apple-Silicon.dmg` (a Mac with an M chip) or
`Hindsight-<version>-macOS-Intel.dmg` and drag Hindsight into Applications. The app isn't notarized
yet: the first time, right-click it in Applications and choose **Open**.

**Linux** (any distribution): put `Hindsight-<version>-Linux-x64.AppImage` (or `-Linux-ARM64`)
where it will stay,
for example `~/Applications`, make it executable (`chmod +x`) and run it. No root needed.
Hindsight starts from that file at every login, so move it before the first run, not after.
The tray icon needs your desktop's AppIndicator support: KDE has it; on GNOME, add the
*AppIndicator and KStatusNotifierItem Support* extension.

When it's done, Hindsight puts Byte the cat in your tray (the menu bar on macOS) and opens
setup. Closing the window keeps it running in the tray. On macOS it also shows in the Dock
while the dashboard is open.

## Setup

The first time you open Hindsight, Byte takes you through a few quick screens:

1. **Sign in with Hack Club.** Your browser opens; sign in there and approve the computer.
   Until you do, time is only counted on your computer and never synced. If the tracker
   doesn't start, this step says why and where its log is, with **Try again**.
2. **Your tools.** Byte connects every agent and editor he finds (the list is below) and
   ticks each one off. If one shows a "!", hover it to see what went wrong.
3. **About you**: display name, country and time zone.
4. **Make it yours**: the look, start at login, and which agent writes your day summaries
   (or none).
5. **Choose what you share**: whether your stats are public (they're private until you turn
   this on), and whether snapshot pictures are uploaded. [privacy.md](https://hindsight.hackclub.com/docs/privacy) has
   the details.

All of it can be changed later in Settings.

Setup comes back if this computer is ever signed out, and you can run it again any time from
**Settings → Setup**.

## What gets set up

- **The tracker runs in the background.** The app starts the Hindsight daemon (the part that
  records and syncs) with no window, and starts it again if it stops. Quitting from the tray
  closes the app but leaves the daemon recording; it stops when you log out.
- **It starts when you log in**, straight into the tray. Turn that off with **Start at login**
  in the tray menu or Settings → Setup.
- **It keeps itself up to date.** A minute after it starts and every six hours, the app looks
  for a newer release on GitHub. It downloads it in the background, checks its signature, and
  installs it once no Hindsight window is open, then starts again in the tray. Nothing asks
  you first.
- **Your tools are connected**, if you have them:
  - **Claude Code**: hooks are added to `~/.claude/settings.json`. The file as it was before
    is kept next to it as `settings.json.before-hindsight`.
  - **Codex**: hooks are added to `~/.codex/hooks.json`. Codex runs them only after you
    trust them once: **Settings > Hooks** in the Codex app, or `/hooks` in the CLI.
  - **OpenCode**: the plugin is put in `~/.config/opencode/plugins/hindsight`.
  - **GitHub Copilot's agent** (VS Code's agent mode and the Copilot CLI): a hooks file of
    Hindsight's own is written to `~/.copilot/hooks/hindsight.json`.
  - **VS Code, Cursor and Antigravity IDE**: the Hindsight extension is installed.
  - **Cursor's agent and Tab**: hooks are added to `~/.cursor/hooks.json`.
  - **Gemini CLI**: hooks named `hindsight` are added to `~/.gemini/settings.json` (or
    `$GEMINI_CLI_HOME/.gemini`), next to yours. Nothing to trust.
  - **Antigravity's agent** (the app, the IDE and the `agy` CLI): hooks are added to
    `~/.gemini/config/hooks.json`.
  - **Zed**: the daemon's path is saved where the Hindsight Zed extension looks for it. The
    extension isn't in Zed's store yet; see [adapters/zed](adapters/zed/README.md) to add it.

  The app checks again at every start, so a tool you install later gets connected then
  (restart Hindsight, or log out and back in). Restart Claude Code, OpenCode or your editor
  once after installing so it picks the changes up.

The installer doesn't add Hindsight to your `PATH`. The daemon's full path for each OS is in
the next section.

## Signing in from a terminal

You don't need this if you signed in during setup. It's for signing in without the app, or to
a different server than the default (`--server https://<server>`):

```powershell
# Windows (PowerShell)
& "$env:LOCALAPPDATA\Hindsight\hindsight-daemon.exe" login
```

```sh
# macOS
/Applications/Hindsight.app/Contents/MacOS/hindsight-daemon login
# Linux
~/.local/share/hindsight/bin/hindsight-daemon login
```

A browser opens to approve the device. After that the daemon syncs every minute.

## Check it works

- Send your agent a prompt, then open the dashboard: **Today** should start counting. If it
  doesn't, **Settings → Setup → Run setup again** shows each tool with a tick or a "!".
- **Settings → Setup** also shows whether this computer is signed in, when it last synced and
  how many events are waiting, with **Sync now**.
- Run the daemon's `status` (same path as `login` above) to see events arriving.

Logs are in the data directory (`%LOCALAPPDATA%\hackclub\hindsight\data` on Windows,
`~/Library/Application Support/org.hackclub.hindsight` on macOS,
`~/.local/share/hindsight` on Linux):

- `daemon.log`: what the background daemon did
- `connect.log`: what was connected at the last start
- `emit.log`: problems recording a Claude Code, Codex, Copilot, Cursor, Antigravity, Gemini CLI or OpenCode event
- `update.log`: what the app's updater did

## Uninstall

**Windows**: *Settings → Apps → Installed apps → Hindsight → Uninstall*. It stops Hindsight,
removes it from login, and takes the Claude Code, Codex, Copilot, Cursor, Gemini CLI and Antigravity hooks, the OpenCode
plugin and the editor extension out again. Your recorded history and device login stay in the data directory,
unless you tick **Delete the application data**.

**macOS and Linux**: first run the daemon's `disconnect` (same path as `login` above), so
Claude Code isn't left calling a daemon that's gone. Then turn off **Start at login** in the
tray, quit Hindsight, and delete the app (macOS) or the AppImage (Linux). On Linux the daemon
keeps running until you log out, from its copy in `~/.local/share/hindsight/bin`; delete
`~/.local/share/hindsight` after that to remove it and your history.

Each repo Hindsight saw you commit in has a small `post-commit` hook. It does nothing once
Hindsight is gone; delete `.git/hooks/post-commit` to remove it.

---

## Building the installer

You need Rust, Node 20+ and, on Linux, Tauri's system libraries (the list is in
[`.github/workflows/ci.yml`](.github/workflows/ci.yml)). From the repo root:

```sh
node scripts/build-installer.mjs
```

It builds the daemon and the VS Code extension, then the app and its installer for this OS:
`target/release/bundle/nsis/*.exe` on Windows, `bundle/dmg/*.dmg` on macOS,
`bundle/appimage/*.AppImage` on Linux. Anything you add is passed to `tauri build` (for
example `--bundles msi`, or `--bundles deb` / `--bundles rpm` for a Linux package). On
Fedora the libraries are `webkit2gtk4.1-devel libayatana-appindicator-gtk3-devel gtk-layer-shell-devel
librsvg2-devel patchelf`. Build the AppImage on the oldest distribution it should run on
(CI uses Ubuntu 24.04): it needs at least the glibc it was built with.

The installer's daemon signs people in at the hosted server. Add `--server <url>` to build
one that signs in to your own (see [deploy](deploy/README.md)); a plain `cargo build` uses
`http://localhost:8080`. With `TAURI_SIGNING_PRIVATE_KEY` set, it also makes the signed files
the app updates itself from ([RELEASING.md](RELEASING.md)).

The **Build** workflow builds the app for every OS on each pull request (not again when it's
merged), and `main` once a week; run it by hand for any other branch. Pushing a `v*` tag runs **Installers**, which builds the signed installers and drafts
a release with them ([RELEASING.md](RELEASING.md)).

How the pieces fit:

- `apps/desktop/src-tauri/tauri.installer.conf.json` adds the daemon (as a Tauri
  `externalBin`, so it's installed next to the app) and the extension package to the bundle.
  It's a separate file because those are build outputs: `tauri dev` and `cargo build` don't
  need them.
- `apps/desktop/src-tauri/windows/hooks.nsh` stops the app and the daemon before the Windows
  installer replaces or removes their files. It runs `hindsight-daemon connect` after
  installing, and `disconnect` when uninstalling.
- `apps/desktop/src-tauri/src/supervisor.rs` runs the daemon in the background, sets up
  start at login, and runs `connect` at every start. It does this only in an installed
  build, so `tauri dev` never registers `target/debug` or rewrites your Claude Code hooks.
  An AppImage mounts at a new `/tmp/.mount_*` path each run, and the daemon writes its own
  path into the tool hooks, so there the app runs a copy of the daemon kept in
  `~/.local/share/hindsight/bin` (updated when a newer AppImage starts).
- `hindsight-daemon connect` / `disconnect` are in
  `crates/hindsight-daemon/src/connect.rs`. You can run them yourself with a `cargo
  install`ed daemon too.
