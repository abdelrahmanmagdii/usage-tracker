# UsageBar

**Codex, Claude, Cursor, OpenCode, Devin, and Antigravity quota windows and reset times, at a glance.**

UsageBar is a small, local-first macOS menu-bar app (with a [Windows beta](#windows-beta)) for seeing current AI-coding quota windows, how much remains, and exactly when each window resets. Codex data comes from your existing Codex login through your own `codex app-server`, which UsageBar starts when it checks: no OpenAI API key and no credential scraping. If Claude Code, OpenCode Go, or Google Antigravity is set up on this Mac, those meters show up too; Cursor and the Devin CLI can be turned on in Settings.

The menu bar shows a `42% · 1:25:49`-style **remaining-percentage** and reset countdown for each provider — how much you have left, matching what the official apps show, so the numbers always agree. By default each meter follows whichever window is most used — for Claude that is often a per-model weekly limit like Fable — and you can pin a specific window in Settings. The tooltip always names the window on display. The popover is built with a native macOS glass (vibrancy) look, and Tibo Watch watches [@thsottiaux](https://x.com/thsottiaux) for surprise-reset announcements and sends a local notification when a fresh one lands.

<img src="docs/usagebar-demo.gif" width="640" alt="UsageBar menu bar and popover scrolling provider quotas">

| Codex meters & reset radar | Claude Code meters |
| :---: | :---: |
| ![Codex quota windows in the popover](docs/usagebar-popover.png) | ![Claude Code quota windows in the popover](docs/usagebar-claude.png) |

*The GIFs are the real app with sample quotas. The stills use preview data.*

By default visible providers share **one** menu-bar icon (`63% · 8%`, Codex · Claude) — the **Compact** layout, which macOS is less likely to hide on a crowded or notched menu bar. Open **Settings** in the popover (or right-click the icon) to switch to **Extended** (one icon per provider), choose which quota window each meter follows — most used, 5-hour, weekly, or a per-model limit like Fable — toggle **Usage Alerts** (notifications at 80% / 95% used and on a fresh window), **Reset Alerts** (Tibo's announcements, with an **Enable notifications** button and a **Send test notification** button that report the real macOS permission and whether macOS accepted the alert — Focus can still hide the banner), **Compact cards** (one row per quota window), and **Launch at Login**. Each tool shows when it last refreshed and flags readings older than 30 minutes, and a window you're burning through quickly shows when it will run out at the current pace.

## Install

Download the `.dmg` from
[Releases](https://github.com/abdelrahmanmagdii/usage-tracker/releases),
open it, and drag UsageBar to Applications. Signed releases are notarized by
Apple, so they open without a security warning. Or build from source below.

**Homebrew (macOS).** This repository is its own tap. Add it once (one time
only), then install:

```sh
brew tap abdelrahmanmagdii/usagebar https://github.com/abdelrahmanmagdii/usage-tracker.git
brew install --cask usagebar
```

Later, run one of these when you need it:

| To | Run |
| --- | --- |
| Upgrade | `brew upgrade --cask usagebar` |
| Uninstall | `brew uninstall --cask usagebar` |

The cask pins the SHA-256 of the published `.dmg`. The app also updates itself,
so `brew upgrade` is optional.

**WinGet (Windows).** Not yet in the community catalog, so these commands work
only once it accepts UsageBar:

```sh
winget install --id AbdelrahmanAmer.UsageBar --exact
winget upgrade --id AbdelrahmanAmer.UsageBar --exact
winget uninstall --id AbdelrahmanAmer.UsageBar --exact
```

The published 0.2.5 release has no WinGet zip and cannot update itself. Its
manifests are committed in
[`packaging/winget/manifests/a/AbdelrahmanAmer/UsageBar/0.2.5`](packaging/winget/manifests/a/AbdelrahmanAmer/UsageBar/0.2.5)
(a bootstrap, not a catalog submission). Releases after 0.2.5 attach
`UsageBar_<version>_winget.zip` with the manifests. To try a manifest folder
before the catalog accepts it, read what the setting allows, enable it in an
administrator terminal, and install from the folder:

```sh
winget settings --enable LocalManifestFiles
winget install --manifest <folder with the three .yaml files>
```

The [public site](https://abdelrahmanmagdii.github.io/usage-tracker/) is the
privacy and support URL. On macOS, UsageBar is distributed as the notarized
GitHub `.dmg`, directly or through the Homebrew cask above — not the Mac App
Store.

Or build it yourself:

```sh
git clone https://github.com/abdelrahmanmagdii/usage-tracker.git
cd usage-tracker
npm install
npm run tauri build
```

The app lands in `src-tauri/target/release/bundle/macos.noindex/` (moved out of
`bundle/macos/` so Spotlight only lists the installed copy) and the `.dmg` in
`bundle/dmg/`. Without the release signing key (`TAURI_SIGNING_PRIVATE_KEY`),
the build skips the signed auto-update bundle and prints a note saying so;
everything else is the same.

Maintainers: see [docs/RELEASING.md](docs/RELEASING.md) for how signed releases are cut.

### Windows (beta)

UsageBar also runs on Windows 10/11 x64. It lives in the system tray instead of
the menu bar, opens the dashboard as a normal window, and adds a small Codex
meter that docks above the taskbar (drag it anywhere, or hide it from the tray
menu). It uses the same tools from their Windows locations.

<img src="docs/usagebar-demo-windows.gif" width="320" alt="UsageBar on Windows: the dashboard with sample quotas">

The Windows installer is not Authenticode-signed, so SmartScreen warns on first
launch. Release builds carry a separate Tauri updater signature, which proves an
update came from this project but does not remove the SmartScreen prompt.
UsageBar 0.2.5 on Windows cannot update itself: install the next version once
by hand or with WinGet. After that, the app checks for updates, downloads and
verifies them in the background, and installs only when you choose **Install
Update and Restart** in the tray menu. Quitting normally drops a downloaded
update and the next launch checks again. To build the per-user installer yourself, follow
[docs/WINDOWS.md](docs/WINDOWS.md), then run `npm ci` and `npm run windows:build`;
the `-setup.exe` lands in `src-tauri/target/release/bundle/nsis/`.

## Requirements

- macOS 10.15 or newer, or Windows 10/11 x64 with WebView2 (beta)
- A working, authenticated `codex` CLI for the Codex meter
- Optional: signed-in Claude Code, Cursor, OpenCode Go, Devin CLI, and/or Antigravity CLI (`agy`) for those meters
- Node.js 22.22+ or 24 LTS (the test DOM, jsdom, needs it; CI uses 24) and Rust for development

## Run locally

```sh
npm install
npm run tauri dev
```

Click the meter icon in the macOS menu bar to toggle the popover. In development, the window also opens on launch for easier inspection.

Demo mode (sample quotas and a localhost control port, for screen recordings) is built only with the `demo` cargo feature: `USAGEBAR_DEMO=1 npm run tauri dev -- --features demo`. Release builds leave it out, so `--demo` and `USAGEBAR_DEMO` do nothing there.

To put the current source on the menu bar for real — building alone only refreshes
`src-tauri/target/release/bundle`, leaving the installed copy behind:

```sh
npm run app:install
```

That builds the app bundle, quits the running copy, replaces `/Applications/UsageBar.app`, and relaunches it.

Useful checks (the CI workflow runs the first six on macOS and the
simulator on Linux for every pull request):

```sh
npm run versions:check   # the eight version fields agree
npm run typecheck
npm test                 # Vitest, plus node --test for tools/
cargo fmt --manifest-path src-tauri/Cargo.toml --check
cargo test --manifest-path src-tauri/Cargo.toml
cargo clippy --manifest-path src-tauri/Cargo.toml --all-targets -- -D warnings
npm run sim:shots -- --prod --strict-csp   # every screen against a simulated backend
npm run check:macos      # lint the macOS-only Rust code from Linux
npm run tauri build -- --debug
```

`npm run sim:shots` screenshots the real frontend in headless Chromium
against a simulated Tauri backend (every scenario, light/dark, roomy/dense,
Settings, onboarding, the widget) and fails on a page error, a console
error, an IPC command the simulator does not know, or, with
`--strict-csp`, a CSP report. Open `sim-shots/index.html` for the contact
sheet; on a pull request, the `sim-shots` artifact of the CI run has the
same. It needs Chromium for the locked Playwright version once:
`npx playwright install chromium`. See
[docs/SIMULATION.md](docs/SIMULATION.md).

`npm run versions:set -- 0.2.5` rewrites every version field at once (see
[docs/RELEASING.md](docs/RELEASING.md)).

`npm run check:macos` runs Clippy for `aarch64-apple-darwin`, so the AppKit
and vibrancy code that only compiles for macOS gets type-checked on a
Linux machine too. It needs `rustup target add aarch64-apple-darwin`, `clang`,
and `llvm-ar`, but no macOS SDK: the few dependencies that compile C or
Objective-C get empty stand-in objects, which is fine because Clippy never
links. On a Mac it is plain `cargo clippy`. Extra Clippy flags go after a
second `--`, e.g. `npm run check:macos -- -- -D warnings` (what CI enforces).

## How it works

For each check (about every 15 minutes, when the popover opens, on a manual refresh) UsageBar starts your own `codex app-server --stdio`. It performs the required `initialize` / `initialized` handshake, reads `account/read`, `account/rateLimits/read`, and (when available) `account/usage/read`, and routes responses by request ID. The App Server stays up while the popover is open and for about a minute after the last check, then exits; while it runs, `account/rateLimits/updated` notifications trigger an immediate refresh. The UI updates countdowns locally once per second; it does not poll App Server for every tick.

Background checks run about every 15 minutes and pause while you are away from the keyboard. Freshness is defended three ways: the process opts out of App Nap (macOS otherwise throttles hidden menu-bar apps until you click them), staleness is measured against the wall clock so checks catch up soon after the Mac wakes from sleep, and a check that fails on a running App Server restarts it instead of retrying a dead pipe.

### Claude Code

Every 15 minutes UsageBar starts your own `claude` and asks it for plan usage over Claude Code's SDK control channel (the `get_usage` request Claude Code documents for usage meters), the way T3 Code does. It names itself to Claude Code as `usagebar`, uses your own Claude settings so the same account answers, and never starts a `.cmd` launcher on Windows (it runs the `claude.exe` behind it). While you have been away from the keyboard for 10 minutes, these checks pause; the next one runs when you are back or open the popover. No prompt is sent, so no model runs and nothing is billed; Claude Code makes its usual usage request with its own login, exactly as `/usage` does. The answer carries the 5-hour and weekly windows, per-model weekly windows such as Fable, and the plan name. Hooks, MCP servers, tools, settings files and the session transcript are all switched off for that process.

For live updates while you work, click **Connect** in Settings (or in the Claude Code section). That sets UsageBar as Claude Code's [status line command](https://code.claude.com/docs/en/statusline) in `~/.claude/settings.json` (or `settings.json` in `CLAUDE_CONFIG_DIR`); a status line you already had keeps working, because UsageBar passes Claude Code's JSON through to it. UsageBar saves only the `rate_limits` numbers to its own data folder. Settings → **Disconnect** puts your old status line back (a one-time copy of the original file is kept as `settings.json.usagebar-backup`). Disconnect before uninstalling UsageBar, or Claude Code's status line will point at a missing program. A symlinked `settings.json` stays a symlink, and a copy of UsageBar running from Downloads or a disk image refuses to connect, since that path disappears.

UsageBar never reads, uses or renews your Claude login and sends nothing to Anthropic itself. If no Claude Code folder exists, the Claude section stays hidden entirely.

### Devin CLI

Off by default; turn it on in Settings. The Devin CLI saves the plan and quota it fetches under `~/.cache/devin/cli/` (or `$XDG_CACHE_HOME/devin/cli/`), and UsageBar reads that file: only the plan name and the daily and weekly windows (a window your plan hides, such as Daily on Max, is left out), never the name or email stored beside them. When the saved quota is older than about 15 minutes (a minute when you open the popover), UsageBar starts your own Devin CLI's protocol server (`devin acp`) for a moment and sends only its `initialize` handshake: no session and no prompt, so nothing runs and nothing is billed. The CLI refreshes its saved quota with its own login, then UsageBar closes it. UsageBar never reads your Devin key and never calls a Devin endpoint itself.

### Cursor (off by default)

Off by default; turn it on in Settings and save a personal API key there. UsageBar reads Cursor usage the way T3 Code does, and never reads the Cursor app's or CLI's own login.

- **The key.** Make one at [grok.com/dashboard/api-keys](https://grok.com/dashboard/api-keys) (Cursor is now called Grok Build): User tab, New API Key, with the "Sign in to the Grok Build CLI and SDK" permission. Keys start with `crsr_` and always expire, so the meter asks for a new one when Cursor stops accepting it. `CURSOR_API_KEY` in UsageBar's environment, if set, is used instead.
- **Where it is kept.** In one file, `secrets/cursor-api-key` in UsageBar's data folder (`~/Library/Application Support/com.abdelrahmanamer.usagebar/` on a Mac). The folder and file can be read only by your account. The key is never shown again, logged, or sent to the app's window.
- **What is sent where.** On each check (about every 15 minutes, paused while you are away, and when you open the popover), UsageBar sends the key to `https://api2.cursor.sh/auth/exchange_user_api_key` for a short-lived token, then sends that token to Cursor's dashboard service (`aiserver.v1.DashboardService/GetCurrentPeriodUsage` on the same host) for the current period's usage. The token is kept in memory for that one check only. Neither request follows a redirect or names UsageBar.
- **Risk.** That dashboard service is not a documented API, so Cursor could change it, and some account risk remains.
- **Revoking.** Delete the key in the Cursor (Grok Build) dashboard, then press **Remove** in Settings to delete the file.

### Antigravity

The app, the IDE and the `agy` CLI share one account quota, and UsageBar gets it only from your own `agy`, the way T3 Code does.

Every 15 minutes UsageBar runs `agy usage --json`, the read-only quota command Google added in Antigravity CLI 1.5.22. It starts no conversation and no model runs; `agy` makes its usual request with its own login. While you have been away from the keyboard for 10 minutes, these checks pause; the next one runs when you are back or open the popover. UsageBar checks `agy --version` once per install and never gives an older `agy` the `usage` command; run `agy update` if the meter asks for 1.5.22. API-key and Cloud project variables are removed for that process, and `agy` is told not to update itself. The answer carries the Gemini and Claude/GPT 5-hour and weekly windows, so the meter also follows what you use in the app and the IDE.

For live updates while `agy` runs, click **Connect** and UsageBar sets itself as the status line command in `~/.gemini/antigravity-cli/settings.json`; `agy` then hands it the same quota each time it redraws. A status line you already had keeps drawing, run by UsageBar with the same JSON. UsageBar saves only the quota, the plan name and a hashed account id, never the email. Settings → **Disconnect from Antigravity CLI** puts your old status line back. A pinned CLI folder in Settings uses only its status line, since `agy usage` reads the sign-in in your home folder.

UsageBar never reads or sends the Antigravity login, never talks to the Antigravity app's private local server or reads the access tokens it keeps for that server (Google added those to keep other programs out, so a meter that reads them risks the account), and never starts the app. Windows read as unused once their reset time passes. If the `agy` CLI folder is not found, the Antigravity section stays hidden.

Protocol assumptions were checked against TypeScript bindings generated by the locally installed Codex CLI (`codex app-server generate-ts`). The renderer intentionally uses narrow, defensive application types so new or unknown response fields do not break the app.

The app is split into:

- `src/features` — Tibo Watch display (merging in local detections)
- `src-tauri/src/reset_feed` — Tibo Watch polling, the `⚡` and reset notifications
- `src/lib` — defensive parsing, formatting, persistence, and reset detection
- `src-tauri/src/codex` — process lifecycle and JSONL protocol routing
- `src-tauri/src/tray/` — menu-bar meter: quota-aware pill icon plus `% · countdown` title
- `tools/tibo-watch` — the zero-cost scraper behind the public reset feed
- `data/resets.json` — the canonical reset event store (edit this to backfill)

## Account sources

Each tool reads one saved login, chosen in **Settings › Accounts**. The built-in choices keep today's behavior: Claude Code and Antigravity are labelled *Automatic*. Devin reads only the Devin CLI's current login, so it has no profiles. **Add local profile…** opens a folder picker for a folder that already holds a separately signed-in login of that tool (nothing is copied), with an optional short name. The folder must hold the tool's usual file:

| Tool | Folder holds |
| --- | --- |
| Codex | `auth.json` (a Codex home, used as `CODEX_HOME` for UsageBar's own `codex app-server` child only) |
| Claude Code | `.credentials.json` (a `CLAUDE_CONFIG_DIR`; Connect edits its `settings.json`) |
| OpenCode Go | `auth.json` with an OpenCode Go key |
| Antigravity | `antigravity-oauth-token` |

**Use profile and restart UsageBar** saves the choice and restarts UsageBar only. The tool's own app is never restarted, and its login is never changed, copied or written. The choice is fixed for the life of the process, so no earlier reading or cached token can outlive a switch. UsageBar never renews a login; the programs it starts for a check (your own `codex`, `claude`, `agy` and `devin`) use their own. A saved folder that goes missing stays selected and reads as unavailable rather than falling back to another login. **Forget profile** removes only UsageBar's reference to a folder. The list lives in `accounts.json` next to the preferences and holds only folder paths, names and ids; if it cannot be read, Settings says so and offers a deliberate reset.

Readings, history, alerts and local reset detection are kept per account. Cards show the active profile and a masked identifier (`a***@example.com`) when the tool names one; a reading with no identifiable account shows its meter but keeps no history and sends no usage alerts.

## Privacy

Private usage stays on this Mac. UsageBar does not read the contents of Codex credential files (a custom Codex profile is only checked for the file's existence), expose authentication tokens, or send quota data to a remote server. The only credential it stores is the Cursor API key, if you save one. The backend strips the account email before state reaches the renderer; only a masked identifier and an opaque account id are kept.

**What each meter reads.** Each implementation is one auditable file:

- Claude Code — [`src-tauri/src/claude.rs`](src-tauri/src/claude.rs) and [`src-tauri/src/official_cli.rs`](src-tauri/src/official_cli.rs): reads no login. Your own `claude` reports usage when asked (no prompt, no model run), and, once connected, its status line passes usage locally. UsageBar itself sends nothing anywhere.
- Codex — [`src-tauri/src/codex/process.rs`](src-tauri/src/codex/process.rs): reads no login. Your own `codex app-server` reports the account and quota.
- Cursor (off by default) — [`src-tauri/src/cursor.rs`](src-tauri/src/cursor.rs): reads no Cursor login. Sends the personal API key you saved in Settings only to `api2.cursor.sh`, to trade it for a short-lived token, and that token only to Cursor's dashboard service on the same host, as T3 Code does.
- OpenCode Go — [`src-tauri/src/opencode.rs`](src-tauri/src/opencode.rs): reads the key OpenCode saved in `auth.json` and sends it only to OpenCode's documented usage endpoint on `opencode.ai`.
- Devin CLI (off by default) — [`src-tauri/src/devin.rs`](src-tauri/src/devin.rs): reads no login. Reads the quota file the Devin CLI saves, and starts your own `devin acp` for a moment (no session, no prompt) when that file is old. UsageBar itself sends nothing anywhere.
- Antigravity — [`src-tauri/src/antigravity.rs`](src-tauri/src/antigravity.rs): reads no login or app token. Your own `agy` reports quota through `agy usage --json` (no conversation, no model run), and, once connected, its status line passes quota locally. UsageBar itself sends nothing anywhere.

Where a meter does use a key (OpenCode Go's saved login, the Cursor API key you give UsageBar), it is **never rotated**, never shown in the UI, and never sent to a UsageBar server. The Cursor key file is the one credential UsageBar itself stores. If a key stops working, the meter says so.

Heads-up: Cursor's dashboard service and the Devin CLI's saved quota file are not documented interfaces, so a vendor change could break those meters until this app is updated. Parsers are defensive and degrade to hiding the section rather than misreporting.

Crash reports are written only to a local file and never uploaded; see [Troubleshooting](#troubleshooting).

Local history is stored in WebView local storage and records only observed percentages and reset timestamps. It is used to flag a **possible** surprise reset when quota jumps substantially before the expected reset time; it never attributes that reset to a person with certainty.

## Tibo Watch

Tibo Watch tracks public surprise-reset announcements without any paid infrastructure:

1. The app reads @thsottiaux's posts straight from the two public Bluesky relays (`thsottiaux-bot.eurosky.social`, `thsottiaux-mirr.selfhosted.social`) every 5 minutes, popover open or not, and again within a minute of the Mac waking and when the popover opens. The rules of `tools/tibo-watch/lib.mjs` (copied in `src-tauri/src/reset_feed/relay.rs`; both are checked against `src/features/tibo-watch/relay-fixtures.json`) keep posts that match reset phrasing, turn "in the next hour" or "tomorrow 10am PST" into an `occursAt` time, and read which plans are covered ("all paid ChatGPT accounts", "Plus and Pro").
2. As a fallback, a GitHub Actions workflow (`.github/workflows/tibo-watch.yml`) runs `tools/tibo-watch/check.mjs` hourly (free on public repos; GitHub often delays these runs by hours) and commits new events to `data/resets.json`, which the app also fetches.
3. Events are merged with locally detected resets and deduped across mirrors by post time. You're notified (if **Reset Alerts** is on) about announcements up to 12 hours old, about scheduled resets until they land, and again when a scheduled reset lands. Older events are recorded silently, so backfilling never floods Notification Center.

The merge **never edits or deletes existing entries**, which makes manual backfill safe. To record historical resets, add entries to `data/resets.json`:

```json
{
  "id": "manual-2025-11-02-1",
  "announcedAt": "2025-11-02T17:30:00Z",
  "occurredAt": "2025-11-02T18:00:00Z",
  "source": "manual",
  "text": "Optional note",
  "sourceUrl": "https://x.com/thsottiaux/status/…"
}
```

Use a unique `id` (a `manual-*` prefix is fine), ISO-8601 timestamps, and `source: "manual"`. Tweet-derived ids are `tibo-<tweet id>` if you want the scraper to recognize a tweet it later finds.

Knobs, all optional:

- `TIBO_BSKY_ACTORS` — comma-separated Bluesky relays, all read and merged (scraper)
- `TIBO_DATA_FILE` — alternate resets.json path (scraper)
- `VITE_TIBO_FEED_URL` — point the app at a forked/self-hosted feed (build-time: set it in the environment of `npm run tauri build`; the Rust build reads it, so a Vite `.env` file does not)

Run the scraper yourself with `node tools/tibo-watch/check.mjs` (`--dry-run` to preview).

## Troubleshooting

### UsageBar disappeared from the menu bar

If UsageBar quits unexpectedly, it saves a short crash report on your machine and, on the next launch, posts one notification about it. While a report exists, the menu bar menu (tray menu on Windows) has **Show Crash Report…**, which reveals the file:

| OS | Crash report |
| --- | --- |
| macOS | `~/Library/Logs/com.abdelrahmanamer.usagebar/crash-report.log` |
| Windows | `%LOCALAPPDATA%\com.abdelrahmanamer.usagebar\logs\crash-report.log` |
| Linux (dev builds) | `~/.local/share/com.abdelrahmanamer.usagebar/logs/crash-report.log` (or under `$XDG_DATA_HOME`) |

Each report has the time (UTC), app version, OS and CPU architecture, the thread, the panic message and source location, and a backtrace (release builds are stripped, so frames are mostly unnamed). The newest five reports are kept. Attach the file to a [GitHub issue](https://github.com/abdelrahmanmagdii/usage-tracker/issues) if you want to report the crash; read it first, it is plain text.

Nothing is sent anywhere: UsageBar has no telemetry. Before a report is written, anything resembling a credential (bearer tokens, `sk-…` keys, JWTs, `token=`/`key=`-style values, long base64 or hex strings) is replaced with `[redacted]`, and your home folder is shortened to `~`. Delete the file at any time; the menu item goes away by the next launch.

Developers can exercise the whole path in a debug build with `USAGEBAR_DEBUG_PANIC=1 npm run tauri dev`, which panics right after the crash hook is installed; launch again without it to see the notification and menu item. Release builds do not contain that switch.

## Known limitations

- The reset feed relies on unofficial X→Bluesky relays of @thsottiaux, which can lag or drop posts; the scheduled workflow retries and simply catches up on the next run. Local on-device reset detection remains as a fallback, and hand-written `manual` entries always win.
- GitHub's scheduled workflows can be delayed by a few minutes under load.
- Auto-updates come from the GitHub release the app is running: a signed `latest.json` is checked periodically and on demand (tray menu → Check for Updates…), and on macOS an update applies on the next restart. On Windows the update downloads but installs only when you choose it in the tray menu. The very first install still needs a manual download (or Homebrew / WinGet).
- A GUI-launched app must still be able to locate an executable `codex` command; common Homebrew paths and the login shell are checked.

## Future ideas

- Richer local history trends and reset correlation
- Local Claude usage history and trends

UsageBar is an independent community project and is not an official OpenAI product.
