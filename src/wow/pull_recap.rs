//! Writes `PullRecap.lua` into a flavor's `SideQuest_Inbox` addon folder once a pull's review finishes (or
//! the bot skipped/failed it), per the companion-to-addon recap contract (`local://pull-analysis-contract.md`
//! section 4). `crate::combatlog::watcher` polls `GET /api/pulls/{id}` until `review_status != "pending"`,
//! builds a [`PullRecap`], and calls [`write`] for every installed flavor.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};

use super::inbox_file::{addon_dir, ensure_addon_dir_and_toc, lua_escape, parse_field};
use crate::config::atomic_write;

const LUA_FILE_NAME: &str = "PullRecap.lua";

/// One line of `review.analysis.callouts`, or a synthesized death-only line when the review has no analysis.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecapLine {
    pub kind: String,
    pub name: String,
    pub text: String,
}

/// Everything [`write`] needs to render one flavor's `PullRecap.lua`.
#[derive(Debug, Clone, PartialEq)]
pub struct PullRecap {
    pub id: String,
    pub url: String,
    pub encounter: String,
    pub attempt: i64,
    pub success: bool,
    /// `None` on a kill or when the site didn't report it.
    pub boss_hp_pct: Option<f64>,
    pub fight_s: i64,
    pub started_at: DateTime<Utc>,
    /// `review.headline`, or `None` when there's no review or it didn't set one.
    pub headline: Option<String>,
    pub lines: Vec<RecapLine>,
    /// Player GUID and last successful cast (Unix seconds) by spell ID.
    pub last_casts: Vec<(String, BTreeMap<u64, i64>)>,
}

/// Writes (or refreshes) `flavor_dir`'s `PullRecap.lua`, creating the `SideQuest_Inbox` folder and its `.toc`
/// first if the officer import never ran. Skips (without writing anything) a pull older than the one already
/// staged there by `started_at`; an equal or newer one replaces it.
pub fn write(flavor_dir: &Path, recap: &PullRecap) -> Result<()> {
    if let Some(staged_started_at) = read_started_at(flavor_dir)
        && recap.started_at < staged_started_at
    {
        return Ok(());
    }
    let dir = ensure_addon_dir_and_toc(flavor_dir).context("preparing SideQuest_Inbox")?;
    atomic_write(&dir.join(LUA_FILE_NAME), render(recap).as_bytes())
        .context("writing PullRecap.lua")
}

fn render(recap: &PullRecap) -> String {
    let mut lines = String::new();
    for line in &recap.lines {
        lines.push_str(&format!(
            "        {{ kind = \"{}\", name = \"{}\", text = \"{}\" }},\n",
            lua_escape(&line.kind),
            lua_escape(&line.name),
            lua_escape(&line.text),
        ));
    }
    let mut casts = String::new();
    if !recap.last_casts.is_empty() {
        casts.push_str("    last_casts = {\n");
        for (guid, spells) in &recap.last_casts {
            write!(casts, "        [\"{}\"] = {{", lua_escape(guid)).unwrap();
            for (spell, at) in spells {
                write!(casts, " [{spell}] = {at},").unwrap();
            }
            casts.push_str(" },\n");
        }
        casts.push_str("    },\n");
    }
    let boss_hp_pct =
        recap.boss_hp_pct.map(|pct| pct.to_string()).unwrap_or_else(|| "nil".to_owned());
    let headline = recap
        .headline
        .as_deref()
        .map(|h| format!("\"{}\"", lua_escape(h)))
        .unwrap_or_else(|| "nil".to_owned());
    format!(
        "-- Written by SideQuest Companion after each boss pull; replaced every pull. Don't edit.\n\
         SideQuestCompanionPullRecap = {{\n\
         \x20   id = \"{id}\",\n\
         \x20   url = \"{url}\",\n\
         \x20   encounter = \"{encounter}\",\n\
         \x20   attempt = {attempt},\n\
         \x20   success = {success},\n\
         \x20   boss_hp_pct = {boss_hp_pct},\n\
         \x20   fight_s = {fight_s},\n\
         \x20   started_at = {started_at},\n\
         {casts}\
         \x20   headline = {headline},\n\
         \x20   lines = {{\n\
         {lines}\
         \x20   }},\n\
         }}\n",
        id = lua_escape(&recap.id),
        url = lua_escape(&recap.url),
        encounter = lua_escape(&recap.encounter),
        attempt = recap.attempt,
        success = recap.success,
        fight_s = recap.fight_s,
        started_at = recap.started_at.timestamp(),
    )
}

/// `started_at` currently staged in `flavor_dir`'s `PullRecap.lua`, if it exists and parses.
fn read_started_at(flavor_dir: &Path) -> Option<DateTime<Utc>> {
    let text = std::fs::read_to_string(addon_dir(flavor_dir).join(LUA_FILE_NAME)).ok()?;
    DateTime::<Utc>::from_timestamp(parse_field(&text, "started_at")?, 0)
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;
    use tempfile::tempdir;

    use super::*;

    fn sample() -> PullRecap {
        PullRecap {
            id: "qw9FRqX5WwZUg1".into(),
            last_casts: vec![],
            url: "https://sidequest-guild.com/pulls/pull/?id=qw9FRqX5WwZUg1".into(),
            encounter: "Onyxia".into(),
            attempt: 5,
            success: false,
            boss_hp_pct: Some(36.6),
            fight_s: 713,
            started_at: Utc.timestamp_opt(1_765_769_937, 0).unwrap(),
            headline: Some("Close, but Flame Breath caught two people in melee.".into()),
            lines: vec![
                RecapLine {
                    kind: "death".into(),
                    name: "Naughty".into(),
                    text: "Naughty died to Flame Breath at 4:26".into(),
                },
                RecapLine {
                    kind: "low_dps".into(),
                    name: "Daniel".into(),
                    text: "Daniel: 310 DPS, needs 450 for an 8:00 kill".into(),
                },
            ],
        }
    }

    #[test]
    fn renders_the_exact_lua_contract_format() {
        let expected = concat!(
            "-- Written by SideQuest Companion after each boss pull; replaced every pull. Don't edit.\n",
            "SideQuestCompanionPullRecap = {\n",
            "    id = \"qw9FRqX5WwZUg1\",\n",
            "    url = \"https://sidequest-guild.com/pulls/pull/?id=qw9FRqX5WwZUg1\",\n",
            "    encounter = \"Onyxia\",\n",
            "    attempt = 5,\n",
            "    success = false,\n",
            "    boss_hp_pct = 36.6,\n",
            "    fight_s = 713,\n",
            "    started_at = 1765769937,\n",
            "    headline = \"Close, but Flame Breath caught two people in melee.\",\n",
            "    lines = {\n",
            "        { kind = \"death\", name = \"Naughty\", text = \"Naughty died to Flame Breath at 4:26\" },\n",
            "        { kind = \"low_dps\", name = \"Daniel\", text = \"Daniel: 310 DPS, needs 450 for an 8:00 kill\" },\n",
            "    },\n",
            "}\n",
        );
        assert_eq!(render(&sample()), expected);
    }

    #[test]
    fn nils_boss_hp_pct_and_headline_when_absent() {
        let mut recap = sample();
        recap.boss_hp_pct = None;
        recap.headline = None;
        let lua = render(&recap);
        assert!(lua.contains("boss_hp_pct = nil,\n"), "{lua}");
        assert!(lua.contains("headline = nil,\n"), "{lua}");
    }

    #[test]
    fn write_creates_the_addon_folder_and_toc_listing_both_files_when_the_officer_import_never_ran()
    {
        let dir = tempdir().unwrap();

        write(dir.path(), &sample()).unwrap();

        let addon_dir = dir.path().join("Interface/AddOns/SideQuest_Inbox");
        let toc = std::fs::read_to_string(addon_dir.join("SideQuest_Inbox.toc")).unwrap();
        assert!(toc.contains("Inbox.lua\nPullRecap.lua\n"), "{toc}");
        assert!(
            addon_dir.join("Inbox.lua").exists(),
            "a placeholder Inbox.lua must exist: the .toc lists it"
        );
        assert!(addon_dir.join("PullRecap.lua").exists());
    }

    #[test]
    fn a_newer_pull_replaces_an_older_staged_one() {
        let dir = tempdir().unwrap();
        let mut older = sample();
        older.id = "older".into();
        older.started_at = Utc.timestamp_opt(1000, 0).unwrap();
        write(dir.path(), &older).unwrap();

        let mut newer = sample();
        newer.id = "newer".into();
        newer.started_at = Utc.timestamp_opt(2000, 0).unwrap();
        write(dir.path(), &newer).unwrap();

        let lua = std::fs::read_to_string(
            dir.path().join("Interface/AddOns/SideQuest_Inbox/PullRecap.lua"),
        )
        .unwrap();
        assert!(lua.contains("id = \"newer\""), "{lua}");
    }

    #[test]
    fn an_older_pull_never_replaces_a_newer_staged_one() {
        let dir = tempdir().unwrap();
        let mut newer = sample();
        newer.id = "newer".into();
        newer.started_at = Utc.timestamp_opt(2000, 0).unwrap();
        write(dir.path(), &newer).unwrap();

        let mut older = sample();
        older.id = "older".into();
        older.started_at = Utc.timestamp_opt(1000, 0).unwrap();
        write(dir.path(), &older).unwrap();

        let lua = std::fs::read_to_string(
            dir.path().join("Interface/AddOns/SideQuest_Inbox/PullRecap.lua"),
        )
        .unwrap();
        assert!(
            lua.contains("id = \"newer\""),
            "an older pull must never replace a newer one: {lua}"
        );
    }
}
