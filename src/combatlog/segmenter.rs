//! Pull segmenter: turns a stream of parsed [`Event`]s into closed [`PullSummary`]s, one per
//! `ENCOUNTER_START..END` (+ 2s log-time tail). A missing `ENCOUNTER_END` closes after 30s of log-time
//! silence between events; a wall-clock watchdog also force-closes a pull if the file stops flushing
//! entirely, so log-time (which only advances on new events) never gets the chance to detect the gap.
//!
//! Mid-file `COMBAT_LOG_VERSION` headers (written at a `/reload`, with older-stamped events flushed right
//! after) never close or extend anything by themselves: their own line's timestamp is not "the latest event
//! stamp seen", so an encounter stays one segment across a reload (see `docs/combat-log-format.md`).

use std::collections::HashMap;
use std::time::{Duration, Instant};

use chrono::{Local, NaiveDateTime};

use super::summary::PullBuilder;
use super::types::{self, Event, EventKind, PullSummary};

/// Log-time gap between consecutive events, with no `ENCOUNTER_END` seen, that abandons an open pull.
const SILENCE: chrono::Duration = chrono::Duration::seconds(30);
/// Extra tail kept after `ENCOUNTER_END` so a boss's killing blow / `UNIT_DIED` (which can land a few ms
/// after END) stays in the segment.
const END_TAIL: chrono::Duration = chrono::Duration::seconds(2);
/// Wall-clock backstop: if nothing has been fed for this long while a pull is open, close it even though
/// log-time (which only moves forward on new events) never saw the gap: WoW quit or crashed mid-pull.
/// The client holds combat log lines back and writes them in bursts, sometimes more than a minute apart
/// (December 2026: 35 s here closed a 12-minute Onyxia pull right after its `ENCOUNTER_START`), so this only
/// catches a log that has really stopped.
const WATCHDOG_WALL_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// Wall-clock approximation of the 2s log-time tail: if nothing new has been fed this long after a pull's
/// `END` was seen, close it rather than waiting indefinitely for another line that may never come. Slightly
/// above [`END_TAIL`] to give poll-interval slack.
const TAIL_WALL_TIMEOUT: Duration = Duration::from_secs(3);

/// The longest flask. A buff older than this that never came off did so out of the log's range.
const BUFF_MAX_AGE: chrono::Duration = chrono::Duration::hours(2);

struct OpenEncounter {
    builder: PullBuilder,
    started_at_log: NaiveDateTime,
    end_log_ts: Option<NaiveDateTime>,
    success: Option<bool>,
    fight_time_ms: Option<u64>,
}

pub struct Segmenter {
    companion_version: String,
    log_file: String,
    tz: Local,
    open: Option<OpenEncounter>,
    zone: Option<String>,
    build: Option<String>,
    last_event_ts: Option<NaiveDateTime>,
    last_wall: Instant,
    /// Opt-in pickup-run scope for the *next* `ENCOUNTER_START` this segmenter sees; set via
    /// [`Self::set_pug`] from the current watcher config/CLI flag. Captured into the open pull's
    /// `PullBuilder` the instant it opens, then left alone for that pull's lifetime even if this flips
    /// mid-fight (e.g. the user toggles PUG mode in settings while a pull is already running).
    pug: bool,
    /// Buffs up on each group member right now, by GUID then spell id, with when they were last applied.
    buffs: HashMap<String, HashMap<u32, NaiveDateTime>>,
}

impl Segmenter {
    pub fn new(companion_version: impl Into<String>, log_file: impl Into<String>) -> Self {
        Self {
            companion_version: companion_version.into(),
            log_file: log_file.into(),
            tz: Local,
            open: None,
            zone: None,
            build: None,
            last_event_ts: None,
            last_wall: Instant::now(),
            pug: false,
            buffs: HashMap::new(),
        }
    }

    /// Sets the pickup-run scope that the next `ENCOUNTER_START` will capture. Safe to call every poll
    /// tick with the live setting/flag; only takes effect for a pull that opens after the call.
    pub fn set_pug(&mut self, pug: bool) {
        self.pug = pug;
    }

    /// Feed one parsed event, in file order. Returns every pull this event closed (normally 0 or 1; 2 only
    /// when an `ENCOUNTER_START` arrives while a previous one is still open with no matching END, an
    /// abandoned-pull edge case).
    pub fn feed(&mut self, event: Event) -> Vec<PullSummary> {
        let mut closed = Vec::new();

        if let EventKind::Header { build, .. } = &event.kind {
            if build.is_some() {
                self.build = build.clone();
            }
            if let Some(open) = &mut self.open {
                open.builder.set_build(build.clone());
            }
            return closed; // the header's own stamp never updates the idle clock (see module docs)
        }

        if let (Some(open), Some(last_ts)) = (&self.open, self.last_event_ts)
            && open.end_log_ts.is_none()
            && event.ts - last_ts >= SILENCE
            && let Some(pull) = self.close_now(last_ts, false)
        {
            closed.push(pull);
        }

        self.last_event_ts = Some(event.ts);
        self.last_wall = Instant::now();

        match &event.kind {
            EventKind::ZoneChange { zone_name, .. } => {
                if zone_name.is_some() {
                    self.zone = zone_name.clone();
                }
                if let Some(open) = &mut self.open {
                    open.builder.set_zone_if_unset(self.zone.clone());
                }
            }
            EventKind::EncounterStart {
                encounter_id,
                name,
                difficulty,
                group_size,
                instance_id,
            } => {
                if self.open.is_some()
                    && let Some(pull) = self.close_now(event.ts, false)
                {
                    closed.push(pull);
                }
                let mut builder = PullBuilder::new(
                    self.companion_version.clone(),
                    self.log_file.clone(),
                    self.zone.clone(),
                    event.ts,
                    super::summary::EncounterInfo {
                        id: *encounter_id,
                        name: name.clone(),
                        difficulty: *difficulty,
                        group_size: *group_size,
                        instance_id: *instance_id,
                    },
                );
                builder.set_build(self.build.clone());
                builder.set_pug(self.pug);
                builder.set_buffs_before(self.buffs_at(event.ts));
                self.open = Some(OpenEncounter {
                    builder,
                    started_at_log: event.ts,
                    end_log_ts: None,
                    success: None,
                    fight_time_ms: None,
                });
                return closed; // nothing to feed a brand new encounter with this same event
            }
            EventKind::AuraApplied { base, spell, aura_type, .. }
            | EventKind::AuraRefresh { base, spell, aura_type }
                if aura_type == "BUFF"
                    && types::is_group(base.dst_flags)
                    && types::is_player_type(base.dst_flags) =>
            {
                if let (Some(guid), Ok(id)) = (&base.dst_guid, u32::try_from(spell.id)) {
                    if let Some(buffs) = self.buffs.get_mut(guid) {
                        buffs.insert(id, event.ts);
                    } else {
                        self.buffs.insert(guid.clone(), HashMap::from([(id, event.ts)]));
                    }
                }
            }
            EventKind::AuraRemoved { base, spell, aura_type, dose: false }
                if aura_type == "BUFF" =>
            {
                if let Some(buffs) =
                    base.dst_guid.as_ref().and_then(|guid| self.buffs.get_mut(guid))
                    && let Ok(id) = u32::try_from(spell.id)
                {
                    buffs.remove(&id);
                }
            }
            _ => {}
        }

        let Some(open) = &mut self.open else { return closed };

        let in_window = match open.end_log_ts {
            Some(end_ts) => event.ts <= end_ts + END_TAIL,
            None => true,
        };
        if in_window && !matches!(event.kind, EventKind::ZoneChange { .. }) {
            open.builder.on_event(&event);
        }

        if let EventKind::EncounterEnd { success, fight_time_ms, .. } = &event.kind {
            open.end_log_ts = Some(event.ts);
            open.success = Some(*success);
            open.fight_time_ms = Some(*fight_time_ms);
        }

        if let Some(end_ts) = open.end_log_ts
            && event.ts >= end_ts + END_TAIL
            && let Some(pull) = self.close_now(event.ts, true)
        {
            closed.push(pull);
        }

        closed
    }

    fn buffs_at(&self, ts: NaiveDateTime) -> HashMap<String, Vec<u32>> {
        let up = |buffs: &HashMap<u32, NaiveDateTime>| {
            buffs.iter().filter(|(_, at)| ts - **at < BUFF_MAX_AGE).map(|(id, _)| *id).collect()
        };
        self.buffs.iter().map(|(guid, buffs)| (guid.clone(), up(buffs))).collect()
    }

    /// Call periodically (e.g. every tailer poll) even with no new lines, so (a) a pull whose `END` already
    /// passed its 2s tail still closes promptly when the log goes quiet right after, and (b) a log that
    /// stops flushing entirely with no `END` still closes an abandoned pull.
    pub fn tick(&mut self, wall_now: Instant) -> Option<PullSummary> {
        let open = self.open.as_ref()?;
        let since_last_event = wall_now.duration_since(self.last_wall);
        if open.end_log_ts.is_some() && since_last_event >= TAIL_WALL_TIMEOUT {
            let end_ts = self.last_event_ts?;
            return self.close_now(end_ts, true);
        }
        if since_last_event >= WATCHDOG_WALL_TIMEOUT {
            let end_ts = self.last_event_ts?;
            return self.close_now(end_ts, false);
        }
        None
    }

    /// Close the open pull (if any) as of `end_ts`. `from_end_marker` picks whether `success`/`fight_ms`
    /// come from the `ENCOUNTER_END` already recorded, or are inferred from the silence/watchdog cutoff.
    fn close_now(&mut self, end_ts: NaiveDateTime, from_end_marker: bool) -> Option<PullSummary> {
        let open = self.open.take()?;
        let (success, fight_ms) = if from_end_marker {
            (open.success.unwrap_or(false), open.fight_time_ms.unwrap_or(0))
        } else {
            let ms = (end_ts - open.started_at_log).num_milliseconds().max(0) as u64;
            (false, ms)
        };
        Some(open.builder.finish(&self.tz, success, fight_ms, end_ts))
    }

    /// Flush any still-open pull (e.g. at shutdown), closed as an unknown-success abandonment.
    pub fn flush(&mut self) -> Option<PullSummary> {
        let end_ts = self.last_event_ts?;
        self.close_now(end_ts, false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::combatlog::parser::{self, LineResult};

    fn ev(line: &str) -> Event {
        match parser::parse_line(line) {
            LineResult::Event(e) => e,
            other => panic!("expected event for {line:?}, got {other:?}"),
        }
    }

    fn start(name: &str, ts: &str) -> Event {
        ev(&format!(r#"{ts}  ENCOUNTER_START,1,"{name}",1,5,33"#))
    }

    fn end(name: &str, ts: &str, success: bool, fight_ms: u64) -> Event {
        ev(&format!(r#"{ts}  ENCOUNTER_END,1,"{name}",1,5,{},{fight_ms}"#, i32::from(success)))
    }

    /// Feeds the tail event (+2s past `end_ts`, "%H:%M:%S.0000" style timestamp) that actually closes a
    /// pull whose `ENCOUNTER_END` already landed, matching `closes_on_end_plus_tail`'s pattern.
    fn tail(after_ts: &str) -> Event {
        ev(&format!("{after_ts}  ZONE_CHANGE,0,\"Nowhere\",0"))
    }

    #[test]
    fn pug_defaults_to_a_guild_pull() {
        let mut seg = Segmenter::new("0.9.0", "WoWCombatLog-test.txt");
        assert!(seg.feed(start("Boss", "11/16/2026 23:00:00.0000")).is_empty());
        assert!(seg.feed(end("Boss", "11/16/2026 23:00:10.0000", true, 10000)).is_empty());
        let closed = seg.feed(tail("11/16/2026 23:00:12.5000"));
        assert_eq!(closed.len(), 1);
        assert_eq!(closed[0].pug, None, "ordinary guild pull must omit the field");
    }

    #[test]
    fn pug_set_before_encounter_start_tags_the_pull() {
        let mut seg = Segmenter::new("0.9.0", "WoWCombatLog-test.txt");
        seg.set_pug(true);
        assert!(seg.feed(start("Boss", "11/16/2026 23:00:00.0000")).is_empty());
        assert!(seg.feed(end("Boss", "11/16/2026 23:00:10.0000", true, 10000)).is_empty());
        let closed = seg.feed(tail("11/16/2026 23:00:12.5000"));
        assert_eq!(closed.len(), 1);
        assert_eq!(closed[0].pug, Some(true));
    }

    #[test]
    fn pug_toggled_mid_pull_does_not_retag_the_open_pull() {
        let mut seg = Segmenter::new("0.9.0", "WoWCombatLog-test.txt");
        assert!(seg.feed(start("Boss", "11/16/2026 23:00:00.0000")).is_empty());
        // Flipping PUG mode on after the pull already opened (e.g. the user toggles Settings mid-fight)
        // must not retroactively tag the pull already in flight.
        seg.set_pug(true);
        assert!(seg.feed(end("Boss", "11/16/2026 23:00:10.0000", true, 10000)).is_empty());
        let closed = seg.feed(tail("11/16/2026 23:00:12.5000"));
        assert_eq!(closed.len(), 1);
        assert_eq!(closed[0].pug, None);

        // The *next* pull opens after the toggle, so it does get tagged.
        assert!(seg.feed(start("Boss 2", "11/16/2026 23:01:00.0000")).is_empty());
        assert!(seg.feed(end("Boss 2", "11/16/2026 23:01:10.0000", true, 10000)).is_empty());
        let closed2 = seg.feed(tail("11/16/2026 23:01:12.5000"));
        assert_eq!(closed2.len(), 1);
        assert_eq!(closed2[0].pug, Some(true));
    }

    #[test]
    fn a_pull_carries_the_games_buff_list_plus_the_ones_it_left_out() {
        let aura = |ts: &str, event: &str, id: u32, kind: &str| {
            ev(&format!(
                r#"{ts}  {event},Player-1,"Azife-Tuil-Normal-US",0x512,0x80000000,Player-1,"Azife-Tuil-Normal-US",0x512,0x80000000,{id},"Buff",0x1,{kind}"#
            ))
        };
        let info = |guid: &str, buffs: &str| {
            ev(&format!(
                "11/16/2026 23:00:00.0010  COMBATANT_INFO,{guid},1,330,1482,[(1,1,1)],(0,0,0,0),[(5404,23,(),(),())]{buffs}"
            ))
        };
        let cast = |guid: &str| {
            ev(&format!(
                r#"11/16/2026 23:00:06.0000  SPELL_CAST_SUCCESS,{guid},"Someone-Else-Normal-US",0x512,0x80000000,0000000000000000,nil,0x80000000,0x80000000,1,"Hit",0x1"#
            ))
        };
        let mut seg = Segmenter::new("0.9.0", "WoWCombatLog-test.txt");
        for event in [
            aura("11/16/2026 20:30:00.0000", "SPELL_AURA_APPLIED", 11, "BUFF"), // ran out unseen
            aura("11/16/2026 22:50:00.0000", "SPELL_AURA_APPLIED", 1293742, "BUFF"),
            aura("11/16/2026 22:51:00.0000", "SPELL_AURA_APPLIED", 12, "BUFF"),
            aura("11/16/2026 22:52:00.0000", "SPELL_AURA_REMOVED", 12, "BUFF"),
            aura("11/16/2026 22:53:00.0000", "SPELL_AURA_APPLIED", 13, "DEBUFF"),
            start("Boss", "11/16/2026 23:00:00.0000"),
            info("Player-1", ",[Player-1,17538,1,Player-2,1249519,1],1,0,0,0"),
            info("Player-2", ""),
            aura("11/16/2026 23:00:05.0000", "SPELL_AURA_APPLIED", 14, "BUFF"), // drunk mid-fight
            cast("Player-1"),
            cast("Player-2"),
            end("Boss", "11/16/2026 23:00:10.0000", true, 10000),
        ] {
            assert!(seg.feed(event).is_empty());
        }
        let pull = seg.feed(tail("11/16/2026 23:00:12.5000")).remove(0);
        let buffs =
            |guid: &str| pull.units.iter().find(|u| u.guid == guid).and_then(|u| u.buffs.clone());
        assert_eq!(buffs("Player-1"), Some(vec![17538, 1249519, 1293742]));
        assert_eq!(buffs("Player-2"), None, "no list is not an empty list");
    }

    #[test]
    fn closes_on_end_plus_tail() {
        let mut seg = Segmenter::new("0.9.0", "WoWCombatLog-test.txt");
        assert!(seg.feed(start("Boss", "11/16/2026 23:00:00.0000")).is_empty());
        assert!(seg.feed(end("Boss", "11/16/2026 23:00:10.0000", true, 10000)).is_empty());
        // within the 2s tail: stays open
        assert!(seg.feed(ev(r#"11/16/2026 23:00:11.5000  UNIT_DIED,0000000000000000,nil,0x80000000,0x80000000,Creature-0-1-1-1-999-00000001,"Boss",0x40a8,0x80000000,0"#)).is_empty());
        let closed = seg.feed(ev("11/16/2026 23:00:12.5000  ZONE_CHANGE,0,\"Nowhere\",0"));
        assert_eq!(closed.len(), 1);
        assert!(closed[0].encounter.success);
        assert_eq!(closed[0].encounter.fight_ms, 10000);
    }

    #[test]
    fn missing_end_closes_after_30s_silence() {
        let mut seg = Segmenter::new("0.9.0", "WoWCombatLog-test.txt");
        assert!(seg.feed(start("Boss", "11/16/2026 23:00:00.0000")).is_empty());
        assert!(seg.feed(ev("11/16/2026 23:00:05.0000  ZONE_CHANGE,0,\"Nowhere\",0")).is_empty());
        // 40s gap with no END: silence timeout should close it, success = false
        let closed = seg.feed(ev("11/16/2026 23:00:45.0000  ZONE_CHANGE,0,\"Nowhere\",0"));
        assert_eq!(closed.len(), 1);
        assert!(!closed[0].encounter.success);
    }

    #[test]
    fn watchdog_closes_when_file_stops_flushing() {
        let mut seg = Segmenter::new("0.9.0", "WoWCombatLog-test.txt");
        assert!(seg.feed(start("Boss", "11/16/2026 23:00:00.0000")).is_empty());
        // A minute without a flush is WoW holding lines back, not a stopped log: the pull stays open.
        assert!(seg.tick(Instant::now() + Duration::from_secs(90)).is_none());
        // no new lines ever arrive again; a long wall-clock gap must still close it.
        let far_future = Instant::now() + WATCHDOG_WALL_TIMEOUT + Duration::from_secs(1);
        let closed = seg.tick(far_future);
        assert!(closed.is_some());
        assert!(!closed.unwrap().encounter.success);
    }

    #[test]
    fn reload_header_with_jumped_timestamp_does_not_close_the_segment() {
        let mut seg = Segmenter::new("0.9.0", "WoWCombatLog-test.txt");
        assert!(seg.feed(start("Boss", "11/16/2026 23:00:00.0000")).is_empty());
        assert!(seg.feed(ev("11/16/2026 23:00:05.0000  ZONE_CHANGE,0,\"Nowhere\",0")).is_empty());
        // A reload header stamped far ahead (current wall time), per the verified doc, must not trip the
        // 30s silence check; events keep flushing with their real (older) stamps right after.
        assert!(seg.feed(ev(
            "11/16/2026 23:10:56.0000  COMBAT_LOG_VERSION,22,ADVANCED_LOG_ENABLED,1,BUILD_VERSION,1.60.1,PROJECT_ID,18",
        )).is_empty());
        assert!(seg.feed(ev("11/16/2026 23:00:06.0000  ZONE_CHANGE,0,\"Nowhere\",0")).is_empty());
        assert!(seg.feed(end("Boss", "11/16/2026 23:00:10.0000", true, 10000)).is_empty());
        // Nothing else arrives in the log after END; the wall-clock tail timeout closes it.
        let closed = seg.tick(Instant::now() + Duration::from_secs(4));
        assert!(closed.is_some());
        let closed = closed.unwrap();
        assert_eq!(closed.encounter.fight_ms, 10000);
        assert!(closed.encounter.success);
    }
}
