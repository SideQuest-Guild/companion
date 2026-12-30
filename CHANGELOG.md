# Changelog

## v0.18.1 (2026-12-30)

### Fixed

- Raiders a boss charmed keep their name, class and gear in pull reviews. Companion used to send them as pets, so the site showed their damage as "Unowned summons".
- Hitting a charmed raider no longer counts as damage done, so DPS can be a little lower on those fights.

## v0.18.0 (2026-12-29)

### New

- Pull reviews show who came without a flask, an elixir, food or a class buff. Companion now sends the buffs everyone had on as the fight started. To add them to a raid you already uploaded, run Companion with `--upload-log` and that night's combat log.

## v0.17.2 (2026-12-28)

### Fixed

- Closing Companion's window on Windows or Linux keeps it running in the tray. It used to quit without a word, so boss pulls stopped uploading until you next signed in to your computer.

## v0.17.1 (2026-12-27)

### Fixed

- Every player in a pull review links to their character page. Companion used to send only first names, so the site could link only players it already knew.

## v0.17.0 (2026-12-24)

### New

- With the Hitchhiker addon, Companion keeps a list of Warlocks who sell summons on your realm, so the next Hitchhiker version can find them on every layer. Nothing about you or your characters is sent.
- The Apps tab is always there and shows which downloads your Discord roles unlock. Choose Refresh after a role change, or Retry if the site couldn't load the list.
- Apps that come with a WoW addon also show on the Addon tab.

## v0.16.1 (2026-12-24)

### Fixed

- Bandalar's health is followed in pull reviews. Four druids with more health watch his fight, and Companion took one of them for the boss, so his health stayed at 100%.
- A wipe no longer uploads as "100% health left" when a stronger enemy was standing nearby without fighting.

## v0.16.0 (2026-12-24)

### New

- Raid reports graph damage, healing and damage taken over the whole fight, from exact totals. Pulls recorded with older versions only show an estimate.

## v0.15.0 (2026-12-24)

### New

- Add pickup logging, mitigation and opt-in launchers for Forever Logs and Warcraft Logs
- Replay saved combat logs with `--upload-log`. Add `--pug` to keep the file out of guild reports.
- Restore recorded raid cooldowns from the latest pull recap.

## v0.14.0 (2026-12-22)

### New

- Record timestamped player hits for pull review
- Capture timed debuffs for pull replays
- Include player casts, gear and talents in pull reviews

## v0.13.0 (2026-12-15)

### New

- After each boss pull, Companion keeps the review's callouts ready for the SideQuest addon's in-game recap, and Overview lists every pull uploaded this session

### Fixed

- Credit summoned totems to their casters and distinguish upload from review completion

## v0.12.2 (2026-12-15)

### Fixed

- Companion keeps a boss pull open while WoW holds combat log lines back, instead of giving up after 35 seconds and losing the pull
- A pull that starts after Companion opened mid-session knows its zone, so the site accepts it
- A pull the site rejects is dropped instead of retried every minute forever

## v0.12.1 (2026-12-15)

### Fixed

- Boss pulls upload again: Companion reads the combat log's new timestamps, which now end in your time zone (20:14:49.171-6)
- A pull whose deaths ended on a hit without overkill is no longer rejected by the site

## v0.12.0 (2026-12-13)

### New

- Install SideQuest Express and Pace from the Addon tab. Companion installs Polestar if you don't have it.
- Install members-only addons into your WoW: Forever folder from Apps, separately from desktop downloads.

### Fixed

- macOS notifications no longer ask you to find an application named `use_default`.
- Demo windows no longer start a real sync or send reminders.

## v0.11.0 (2026-12-12)

### New

- An Apps tab lists any members-only app an officer has given you access to, and downloads the release built for your computer, checksum-verified against the site

## v0.10.0 (2026-12-11)

### New

- Companion follows WoW's combat log and uploads each boss pull the moment it ends, so the raid can open a replay, deaths, avoidable damage and coaching notes seconds after a wipe or kill

## v0.9.0 (2026-11-13)

### New

- Every member's companion uploads their sign-ups and directory entry on each /reload or logout, and shows live standings, events with the recruitment drive leaderboard, and the guild roster and news
## v0.8.0 (2026-11-13)

### New

- Site data reaches the addon with a /reload: the companion keeps it ready in its own SideQuest_Inbox addon, even while WoW is running
## v0.7.0 (2026-11-08)

### New

- Addon updates are checked every 15 minutes while WoW is running, and app updates every hour
## v0.6.0 (2026-11-08)

### New

- Check for updates and a version picker to roll the addon back, and save files with non-UTF-8 text sync again
## v0.5.0 (2026-11-07)

### New

- Addon updates install on their own by default, checked hourly, and the game tells you to /reload
## v0.4.3 (2026-11-07)

### Fixed

- The addon updates while WoW is running, and /reload loads it
- Save-file paths show with Windows backslashes throughout
## v0.4.2 (2026-11-06)

### Fixed

- Sync now says why nothing was sent (no WoW install, no save file, no export yet, switched off, or already uploaded) and Settings shows each save file Companion watches; Windows installs registered under the 64-bit registry key are found too
## v0.4.1 (2026-11-05)

### Fixed

- On Windows the app updates itself by running the release's setup, which closes, replaces and restarts it, and a failed update says why
## v0.4.0 (2026-11-05)

### New

- Windows releases include a setup.exe that installs the app, closes and replaces an older copy, and adds Start menu and uninstall entries

### Fixed

- Opening the app while it runs in the tray brings its window back, even after you closed it, and the tray's Open does too
- The companion only lists WoW Forever folders, not Retail or Classic ones the SideQuest addon doesn't run in
- The addon only shows an update when the installed version is older, and its version no longer reads vv0.5.2
## v0.3.3 (2026-11-05)

### Fixed

- On Windows the room links work again and the minimize, maximize and close buttons sit whole in the window's corner
## v0.3.2 (2026-11-05)

### Fixed

- On Windows the app no longer opens a console window next to it
- The app finds WoW wherever Battle.net installed it, and a WoW folder added from inside _forever_ or AddOns still works
## v0.3.1 (2026-11-05)

### Fixed

- Answered events and successful syncs show a check mark instead of a grey question mark
- Change in Settings → Reminders on the Events tab is a link that opens Settings at Reminders
## v0.3.0 (2026-11-05)

### New

- The app installs its own updates and restarts into them, on by default; Settings > Install app updates automatically turns it off
## v0.2.1 (2026-11-05)

### Fixed

- Messages in the corner wrap onto a second line instead of running off the window, and keep their close button
## v0.2.0 (2026-11-05)

### New

- The Raids tab is now Events, listing every kind of guild event with the site's names (World Boss, PvP, Social, ...), reminders can be picked for each kind, and Sync now shows Syncing while it works

### Fixed

- Sync now always answers: it says when there's nothing new to upload or why it can't sync, and retries an account that's waiting after a failed upload
## v0.1.0 (2026-10-30)

### New

- SideQuest Companion, a native tray app for Windows, macOS and Linux that syncs the SideQuest addon with sidequest-guild.com
