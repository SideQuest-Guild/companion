# SideQuest Companion

A system-tray app for the [SideQuest](https://github.com/SideQuest-Guild/addon) guild addon. It watches the addon's
save file, uploads new raid records to [sidequest-guild.com](https://sidequest-guild.com) as soon as they appear,
stages the site's reply back for the addon to pick up at your next `/reload`, keeps the addon itself up to date, and
reminds you before guild events. It's a small native app built with [GPUI](https://www.gpui.rs/) -- no browser, no webview,
just a window that draws itself.

![Overview tab: last sync, upcoming raid, addon version](docs/screenshots/overview.jpg)

## Install

Download the file for your system from the [latest release](https://github.com/SideQuest-Guild/companion/releases/latest):

| System | File |
|---|---|
| Windows (Intel/AMD) | `sidequest-companion-X.Y.Z-windows-x86_64-setup.exe` |
| Windows (ARM) | `sidequest-companion-X.Y.Z-windows-aarch64-setup.exe` |
| macOS (Intel or Apple Silicon) | `sidequest-companion-X.Y.Z-macos-universal.zip` |
| Linux (x86_64) | `sidequest-companion-X.Y.Z-linux-x86_64.tar.gz` |

**macOS:** unzip, drag `SideQuest Companion.app` wherever you like, and open it. The app is signed with an ad-hoc
signature (not a paid Apple Developer certificate), so the first launch is blocked by Gatekeeper. Either right-click
the app and choose **Open**, or run `xattr -d com.apple.quarantine "SideQuest Companion.app"` once, then launch it
normally from then on.

**Windows:** run the setup file. SmartScreen will warn about an unrecognized app the first time; click **More info**,
then **Run anyway**. This isn't a sign the file is unsafe. See [Verifying a download](#verifying-a-download) to check
it yourself. Setup installs the app for you alone (no admin prompt) in `%LOCALAPPDATA%\Programs\SideQuest Companion`,
adds it to the Start menu, and closes and replaces an older copy if one is running, including one you unzipped
yourself. Uninstall it from **Settings → Apps**; your sign-in and settings stay in `%APPDATA%` in case you reinstall.
The `-windows-x86_64.zip` holds the bare `sidequest-companion.exe` if you'd rather not install.

**Linux:** untar anywhere, then run `sidequest-companion`. The tarball also has a `.desktop` file and an icon if you
want it in your app launcher: copy `sidequest-companion.desktop` to `~/.local/share/applications/` and
`sidequest-companion.png` to `~/.local/share/icons/hicolor/256x256/apps/`, fixing the `Exec=`/`Icon=` paths to point
at where you put the binary.

## Set up

1. Open the companion and choose **Sign in with sidequest-guild.com**. Your browser opens the site's sign-in page
   with a short code; check it matches the code in the app and click **Authorize**. You need to be signed in to the
   site as a guild member. The app shows nothing else until you sign in, so people outside the guild see nothing.
2. That's it. The companion keeps its sign-in in your OS keyring, never in a plain settings file, and finds your WoW
   installation on its own, wherever Battle.net put it. If it can't, open **Settings → WoW Folders**, choose
   **Add folder** and pick your `World of Warcraft` folder.

Sites that are too old for browser sign-in still work: open **Use a token instead** in **Settings** and paste a sync
token from [sidequest-guild.com/officers/sync/](https://sidequest-guild.com/officers/sync/).

To sign out, use **Sign out** in **Settings**, or revoke the companion on your
[account page](https://sidequest-guild.com/account/). Either one cancels its sign-in on the site.

## What it does

Every member gets:

- **Auto-sync:** whenever the addon writes a new `SQX1:` export to `SideQuest.lua` (on logout or `/reload`), the
  companion uploads it within a few seconds and shows the result in its **History** tab. An officer's export carries
  the full raid night (sessions, encounters, loot, awards and more); a member's export carries only their own
  character directory entry and their own event sign-ups, so your sign-up reaches the site even when no officer is
  online.
- **Live guild data:** the **Standings** tab shows your EP/GP/PR and rank plus the top 10; **Events** shows the
  site's scheduled events with who's going and your own answer, and a running recruitment drive's leaderboard and
  your own recruits; **Guild** shows the roster (who's online, their level and class) and the latest guild news.
  The companion refreshes this when it starts, right after every sync, and every couple of minutes while it runs.
- **Addon updates:** the companion checks the addon's GitHub releases every hour, and every 15 minutes while WoW is
  running, against the version installed in your `AddOns` folder and installs a new one on its own, the same zip
  CurseForge serves, checked against the release's `SHA256SUMS.txt` first. Switch off **Install updates
  automatically** in Settings to install them in a click instead.
  WoW doesn't have to be closed: like CurseForge, it swaps the files in place, and the addon pops up a notice in game
  to `/reload`, which loads the new version. **Check for updates** on the Overview and Addon tabs checks right away
  instead of waiting for the next scheduled check. Click the chevron beside a flavor's installed version to pick from its
  released versions (drafts and prereleases aren't offered) and install that one instead of the latest -- handy for
  rolling back a release with a bug. Installing anything older than the latest pins it: the companion leaves that
  flavor alone until you install the latest again (the dropdown's "(latest)" entry, or **Back to latest** next to the
  "Pinned to vX" notice that replaces the update button while pinned), which also turns auto-update back on.
- **SideQuest Express:** under **Addon**, choose **Install Express** beside your Forever folder. This installs
  the Alliance 1–60 guide and the Pace XP timer. If Polestar is missing, Companion downloads it from the
  official release. Restart WoW, type `/polestar guides`, and choose **Community guides → SideQuest Express**.
- **Hitchhiker's summons:** if you have the [Hitchhiker](https://github.com/SideQuest-Guild/hitchhiker) addon, the
  companion fetches the public list of Warlocks who sell summons through Wuber for the servers you play on, every 15
  minutes, and keeps it in a small addon folder, `SideQuest_Drivers`. Hitchhiker reads it at login and `/reload` and
  asks them itself, so it finds them on every layer. Nothing about you or your characters is sent. Without Hitchhiker,
  the companion skips this.
- **Event reminders:** a notification before guild events you're signed up for (or every event, your choice), for
  the kinds you pick (raids, dungeons, world bosses, socials and more), from your own calendar on the site.
- **App updates:** the companion checks its own releases every hour and, unless you switch off **Install app updates
  automatically** in Settings, installs a new version on its own after checking it the same way, then restarts into
  it. With the switch off it tells you a new version is out and installs it in a click.
- **Apps:** check which downloads your Discord roles unlock. Choose **Refresh** after a role change, or
  **Retry** if the site couldn't load the list. Apps with a WoW addon also appear under **Addon** beside
  SideQuest Express. **Install addon** installs it directly into the
  `Interface/AddOns` folder shown. Restart WoW to pick it up. **Download desktop app** saves the separate
  application built for your computer to your Downloads folder
  (checked against the site's own checksum first) and opens it for you -- a Windows installer launches right
  away, everything else reveals its folder.

Officers also get:

- **Import staging:** after an upload, and every 5 minutes while WoW is running, the companion asks the site for
  the matching `SQI1:` game import and keeps it ready in a small addon folder it manages, `SideQuest_Inbox`, next
  to the SideQuest addon. `SideQuest_Inbox` lists SideQuest as a dependency, so WoW shows it nested under
  SideQuest in the AddOns list and only loads it when SideQuest itself is enabled. Typing `/reload` in game
  always loads the newest one, whether or not WoW was ever closed. The first time this ships, WoW needs one full
  restart so it notices the new `SideQuest_Inbox` folder; after that, `/reload` is all it takes. Nobody has to
  copy and paste an import string by hand.

## After-pull review

Companion watches the combat log while you play. No `/reload` is needed. Once the game writes the end of a
boss fight, Companion waits a few seconds for late hits and uploads a short summary. The game can buffer log
entries, so the upload may not happen immediately. **Overview** shows whether Companion found the log and links
to the replay. The [pull list](https://sidequest-guild.com/pulls/) and Discord post update when analysis finishes.

The in-game recap includes the last successful cast of each spell per player. Plane uses those timestamps
at login or `/reload` to recover missed raid cooldowns without restarting them from the time you reload.

**What's uploaded:** only a summary built from the fight between `ENCOUNTER_START` and `ENCOUNTER_END` --
positions, health, deaths, damage taken, debuffs, enemy casts, interrupts, dispels and the buffs each player had on
as the fight started (flask, elixirs, food, class buffs) -- never the raw combat log file, and never anything from outside a boss pull (trash, downtime between pulls, or your General chat). The
summary also keeps the hardest individual hits taken by players across the whole pull (up to 4096 total, not
per survivor, oldest first) so the review timeline can show exactly what landed and when, not just per-spell
totals, and the exact start and end of each hostile debuff on a player (up to 4096, application order) so the
timeline can show when a debuff was actually up, not just its total uptime. Turn it off any time with **Upload
boss pulls for review** in Settings → Sync (on by default). Turn on **Notify when a boss pull uploads** there for
a desktop notification.

**PUGs:** the site sorts raids by itself. If fewer than half the group is in the guild, the pull goes to your own
**My PUGs** list. It still posts to the guild's Discord. If it guesses wrong, open [Pull reviews](https://sidequest-guild.com/pulls/) and move the night.

**PUG mode:** off by default, to mark a run as a PUG whoever is in it. Turn on **PUG mode** in Settings → Sync
before a pickup pull and back off afterward: every pull that *starts* while it's on is tagged as a pickup run, so
its review link is unlisted and shareable but never posted to the guild or indexed with your guild's pulls.
Flipping it mid-pull only affects pulls that open afterward; a pull already in progress keeps the scope it
started with. Ordinary guild pulls never send this tag.

**Uploading a log by hand:** Companion only uploads pulls as they happen. To upload a raid night it missed, run
it with `--upload-log` and the combat log file, for example
`"SideQuest Companion.exe" --upload-log "C:\...\_forever_\Logs\WoWCombatLog-121625_201502.txt"`. It uploads
every boss pull in that file with your sync token and exits; pulls the site already has are skipped. Add
`--dry-run` to only list them, or `--pug` to tag every pull in the file as a pickup run (the file is one run, so
unlike the Settings toggle this is all-or-nothing per file). Each pull's zone, boss and the site's answer go to
the log file (see [Settings and logs](#settings-and-logs)), so a pull the site turns down says why.

**Turning on Advanced Combat Logging:** enable **Options → Network → Advanced Combat Logging** for positions
and health. If recording is not already active, type `/combatlog` in game to start writing the log.
If it's off, Overview says so next to the pull review chamber.

**Privacy:** anyone with a review link can see the group's names, performance history and other pulls
from that night. PUG mode keeps those pulls out of the guild feed, rankings and Discord. It does not
control what other players upload or what an external logging client publishes.

## Live logging

Settings → **Live Logging** can launch your own installed [Forever Logs Uploader](https://foreverlogs.gg/live-log-uploader)
and/or [Warcraft Logs desktop client](https://www.warcraftlogs.com/client/download) for real-time combat log
streaming to those sites. This is entirely opt-in and separate from SideQuest's own pull review above:

- **Choose…** opens a native file picker so you point Companion at the app you already installed; it never
  downloads, installs, or updates either app itself, and there's no public upload API it calls instead.
- **Launch** starts that exact path once, the same as double-clicking it — no arguments, no shell. You still
  have to sign in and turn on live logging *inside* the app yourself; Companion only opens it.
- **Launch with Companion** starts the chosen client each time Companion starts. It defaults off for
  each client and resets when you choose a different executable. Set log visibility in the client.
- **Get** opens the official download page if you don't have the app yet.
- **Open Logs folder** opens a flavor's `Logs` folder directly, for uploading a saved combat log file by hand in
  either app's own UI.

## Settings and logs

| What | macOS | Windows | Linux |
|---|---|---|---|
| Settings | `~/Library/Application Support/com.SideQuest-Guild.SideQuest-Companion/` | `%APPDATA%\SideQuest Guild\SideQuest Companion\config\` | `~/.config/sidequestcompanion/` |
| Logs | `~/Library/Application Support/com.SideQuest-Guild.SideQuest-Companion/logs/` | `%APPDATA%\SideQuest Guild\SideQuest Companion\data\logs\` | `~/.local/share/sidequestcompanion/logs/` |

Logs never contain your sync token, calendar URL, or raw addon export data.

## Verifying a download

Every release asset is built by GitHub Actions from a signed tag and attested with build provenance. With the
[GitHub CLI](https://cli.github.com/) installed:

```sh
gh attestation verify sidequest-companion-0.1.0-macos-universal.zip --repo SideQuest-Guild/companion
```

To check that a file is the one published in that release, which can't be changed after it's published:

```sh
gh release verify-asset v0.1.0 sidequest-companion-0.1.0-macos-universal.zip --repo SideQuest-Guild/companion
```

Or check it against the published checksums:

```sh
sha256sum --ignore-missing -c SHA256SUMS.txt
```

See [SECURITY.md](SECURITY.md) for what else is in scope and how to report a problem privately.

## Development

```sh
make install   # rustup components + cargo-deny
make ci         # fmt check, clippy, tests, cargo-deny -- same as CI
make run        # run the companion
make demo       # run it against fixture data, no real WoW install or network needed
```

On Linux you'll need GPUI's build dependencies first; see the `Install Linux build dependencies` step in
[`.github/workflows/ci.yml`](.github/workflows/ci.yml) for the exact package list. On macOS you need full Xcode
installed (not just the Command Line Tools), since GPUI compiles Metal shaders at build time.

`make bundle-macos` builds a release binary and assembles a local, ad-hoc-signed `SideQuest Companion.app` using the
same script (`packaging/macos/bundle.sh`) the release workflow uses, so you can test the bundle without waiting on CI.

Screenshots for this README live in `docs/screenshots/`: `gate.jpg`, `sign-in.jpg`, `overview.jpg`,
`overview-member.jpg`, `standings.jpg`, `history.jpg`, `addon.jpg`, `events.jpg`, `guild.jpg`, `settings.jpg`.

### Releasing

Commit subjects follow [Conventional Commits](https://www.conventionalcommits.org/).
[git-cliff](https://git-cliff.org/) builds `CHANGELOG.md` from them; `feat`, `fix` and `perf` commits are listed and
the rest are left out.

```sh
git cliff --tag v0.2.0 -o CHANGELOG.md
git commit -am "docs: changelog for v0.2.0"
git tag -s v0.2.0 -m "SideQuest Companion v0.2.0"
git push origin main v0.2.0
```

Pushing the tag builds every platform asset, writes that version's release notes, signs build provenance and an SBOM
for each asset, and publishes them as a GitHub release. A published release's files can't be changed, and `v*` tags
can't be moved or deleted, so a bad release is fixed with a new version.

To test the workflow without releasing, run it by hand from the Actions tab with the tag left blank. It builds and
signs every asset using the current `Cargo.toml` version and leaves a draft release named `dry-run-<run id>` that you
can delete. Running it by hand with an existing tag, such as `v0.1.0`, rebuilds and republishes that tag.

`main` takes signed commits only, and force pushes and deleting it are blocked.

## License

MIT. See `LICENSE`.
