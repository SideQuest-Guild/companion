//! Manual pull upload (`--upload-log <file> [--dry-run]`): reads a whole combat log file from the start,
//! segments every boss pull in it the same way the live watcher does, and uploads each one. The watcher only
//! follows new lines and drops a pull the site rejects, so this is how a missed raid night gets reviewed after
//! the fact, and how to see why a pull never showed up: every pull's zone and the site's answer are logged.
//! The site dedupes by encounter and start time, so running it twice on the same file is safe.

use std::fs::File;
use std::io::{BufRead as _, BufReader};
use std::path::Path;

use anyhow::{Context as _, Result};
use chrono::Local;

use crate::api;
use crate::config;
use crate::secrets;

use super::parser::{self, LineResult};
use super::segmenter::Segmenter;
use super::types::PullSummary;
use super::watcher::gzip;

/// Every boss pull in `path`, in file order. A pull still open at the end of the file is closed as a wipe.
/// `pug` tags every pull in the file as an opt-in pickup run (`PullSummary.pug`); `false` leaves them as
/// ordinary guild pulls.
pub fn pulls_in_file(path: &Path, pug: bool) -> Result<Vec<PullSummary>> {
    let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
    let mut segmenter = Segmenter::new(env!("CARGO_PKG_VERSION"), file_name);
    segmenter.set_pug(pug);
    let mut pulls = Vec::new();
    for line in BufReader::new(file).split(b'\n') {
        let line = line.with_context(|| format!("reading {}", path.display()))?;
        let line = String::from_utf8_lossy(line.strip_suffix(b"\r").unwrap_or(&line)).into_owned();
        if let LineResult::Event(event) = parser::parse_line(&line) {
            pulls.extend(segmenter.feed(event));
        }
    }
    pulls.extend(segmenter.flush());
    Ok(pulls)
}

/// Uploads every pull in `path` with the signed-in sync token (or only lists them when `dry_run`), logging
/// one line per pull. Returns how many the site did not take. `pug` is the same opt-in pickup-run tag as
/// the Settings toggle: pass it only when this file is a pickup run, never for guild content.
pub async fn upload_log(path: &Path, dry_run: bool, pug: bool) -> Result<usize> {
    let pulls = pulls_in_file(path, pug)?;
    tracing::info!("{} boss pull(s) in {}", pulls.len(), path.display());
    let upload = if dry_run {
        None
    } else {
        let token =
            secrets::get_token()?.context("no sync token: sign in to SideQuest Companion first")?;
        Some((api::client()?, config::load_settings().site_url, token))
    };

    let mut failed = 0;
    for pull in &pulls {
        let enc = &pull.encounter;
        let label = format!(
            "{} {} ({}) {} after {}s: zone {:?}, difficulty {}, {}-player, logger {:?}",
            pull.started_at.with_timezone(&Local).format("%Y-%m-%d %H:%M:%S"),
            enc.name,
            enc.id,
            if enc.success { "kill" } else { "wipe" },
            enc.fight_ms / 1000,
            enc.zone,
            enc.difficulty,
            enc.group_size,
            pull.source.logger.name,
        );
        let Some((client, site, token)) = &upload else {
            tracing::info!("{label}");
            continue;
        };
        let body = gzip(&serde_json::to_vec(pull)?)?;
        match api::upload_pull(client, site, token, body).await {
            Ok(resp) => tracing::info!(
                "{label} -> {} {}",
                if resp.duplicate { "already on the site:" } else { "uploaded:" },
                resp.url
            ),
            Err(err) => {
                failed += 1;
                tracing::warn!("{label} -> NOT uploaded: {err:#}");
            }
        }
    }
    Ok(failed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::combatlog::types::UnitKind;

    #[test]
    fn finds_every_pull_in_a_real_log() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/combatlog/acl_on_dungeon_boss.txt");
        let pulls = pulls_in_file(&path, false).unwrap();
        assert_eq!(pulls.len(), 1);
        let pull = &pulls[0];
        assert_eq!(pull.encounter.name, "Fenrus the Devourer");
        assert_eq!(pull.encounter.zone, "Shadowfang Keep");
        assert!(pull.encounter.success);
        assert_eq!(pull.source.log_file, "acl_on_dungeon_boss.txt");
        assert_eq!(pull.pug, None, "guild (non-pug) upload must omit the field, not send false");
    }

    #[test]
    fn pug_tags_every_pull_in_the_file_guild_omits_it() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/combatlog/acl_on_dungeon_boss.txt");
        let pug_pulls = pulls_in_file(&path, true).unwrap();
        assert_eq!(pug_pulls.len(), 1);
        assert_eq!(pug_pulls[0].pug, Some(true));
        let guild_pulls = pulls_in_file(&path, false).unwrap();
        assert_eq!(guild_pulls[0].pug, None);
    }

    #[test]
    fn closes_a_pull_left_open_at_the_end_of_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("WoWCombatLog.txt");
        std::fs::write(
            &path,
            "11/16/2026 23:00:00.0000  ZONE_CHANGE,33,\"The Barrow Deeps\",1\r\n\
             11/16/2026 23:00:01.0000  ENCOUNTER_START,1,\"Boss\",1,10,33\r\n\
             11/16/2026 23:00:09.0000  ZONE_CHANGE,33,\"The Barrow Deeps\",1\r\n",
        )
        .unwrap();
        let pulls = pulls_in_file(&path, false).unwrap();
        assert_eq!(pulls.len(), 1);
        assert_eq!(pulls[0].encounter.zone, "The Barrow Deeps");
        assert!(!pulls[0].encounter.success);
        assert_eq!(pulls[0].encounter.fight_ms, 8000);
    }

    /// Four druids with more health than Bandalar watch his whole fight; none of them is the boss.
    #[test]
    fn an_onlooker_with_more_health_is_not_the_boss() {
        let player = "Player-1,\"Legs-Realm\",0x512,0x80000000";
        let creature = |id: u32, name: &str| {
            format!("Creature-0-1-2981-1-{id}-0000000001,\"{name}\",0x10a48,0x80000000")
        };
        let advanced = |id: u32, hp: u32| {
            format!(
                "Creature-0-1-2981-1-{id}-0000000001,0000000000000000,{hp},{hp},0,0,0,0,0,0,1,0,0,0,\
                 -5044.00,4860.00,0,1.0000,63"
            )
        };
        let at = "12/23/2026 23:54";
        for encounter in ["Bandalar", "Priestess of the Eclipse"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("WoWCombatLog.txt");
            let (boss, druid) = (creature(249790, "Bandalar"), creature(250083, "Lady Starsong"));
            let (boss_state, druid_state) =
                (advanced(249790, 1_505_108), advanced(250083, 2_125_489));
            let lines = [
                format!("{at}:00.0000  ENCOUNTER_START,3337,\"{encounter}\",242,20,2981"),
                format!(
                    "{at}:01.0000  SPELL_CAST_SUCCESS,{druid},0000000000000000,nil,0x80000000,0x80000000,\
                     1,\"Renew\",0x2,{druid_state}"
                ),
                format!(
                    "{at}:02.0000  SPELL_DAMAGE,{player},{boss},2,\"Judgement\",0x2,{boss_state},\
                     82,115,-1,1,0,0,0,nil,nil,nil,ST"
                ),
                format!("{at}:09.0000  ENCOUNTER_END,3337,\"{encounter}\",242,20,1,9000"),
            ];
            std::fs::write(&path, lines.join("\r\n")).unwrap();
            let pull = pulls_in_file(&path, false).unwrap().remove(0);
            let largest = pull.units.iter().filter_map(|u| u.max_hp).max();
            assert_eq!(largest, Some(2_125_489), "the druid's health was read");
            let bosses: Vec<_> = pull
                .units
                .iter()
                .filter(|u| u.kind == UnitKind::Boss)
                .map(|u| (u.name.as_str(), u.max_hp))
                .collect();
            assert_eq!(bosses, [("Bandalar", Some(1_505_108))], "{encounter}");
        }
    }
}
