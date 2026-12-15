//! Builds a [`PullSummary`] from a stream of parsed [`Event`]s for one encounter, without holding the
//! fight's raw lines: every event updates small running per-unit accumulators, and the few row lists
//! (deaths, casts, interrupts, ...) are capped per the contract as they're collected.

use std::collections::{BTreeMap, HashMap};

use chrono::{DateTime, NaiveDateTime, TimeZone, Utc};

use super::parser::{npc_id_from_guid, player_short_name};
use super::types::{
    self, Advanced, Base, DamageTaken, Death, DebuffUptime, Dispel, Encounter, EnemyCast, Event,
    EventKind, Interrupt, KillingBlow, Logger, PullSummary, RecapRow, Source, TrackRow, Tracks,
    Unit, UnitKind, UnitTotals,
};

const TRACK_STEP_MS: u64 = 500;
const BOSS_HP_STEP_MS: u64 = 1000;
const RECAP_WINDOW_MS: u64 = 10_000;
const RECAP_MAX_ROWS: usize = 15;
const RECAP_BUFFER_CAP: usize = 64;
const ENEMY_CAST_CAP: usize = 2000;
const NPC_CAP: usize = 40;
/// `SWING_DAMAGE` / `SWING_DAMAGE_LANDED` twins land within ~0.11s of each other per the verified doc; 250ms
/// gives slack without risking pairing unrelated hits of the same amount.
const SWING_TWIN_WINDOW_MS: i64 = 250;

#[derive(Debug, Default, Clone)]
struct UnitAccum {
    guid: String,
    name: String,
    flags: u32,
    owner_guid: Option<String>,
    max_hp: u64,
    spec: Option<u32>,
    ilvl: Option<f64>,
    npc_id: Option<u64>,
    last_pos: Option<(f64, f64)>,
    last_hp_pct: Option<f64>,
    damage_done: i64,
    damage_taken_total: i64,
    healing_done: i64,
    overhealing: i64,
}

#[derive(Clone)]
struct LastHit {
    source: usize,
    spell_id: u64,
    spell_name: String,
    amount: i64,
    overkill: i64,
}

struct OpenDebuff {
    applied_at_ms: u64,
    count: u32,
    uptime_ms: u64,
}

/// Streaming builder: one per open encounter. `on_event` is called for every event inside the segment
/// (including the END's 2s tail); `finish` classifies units, caps rows, and produces the payload.
pub struct PullBuilder {
    companion_version: String,
    log_file: String,
    build: Option<String>,
    zone: Option<String>,
    started_at_log: NaiveDateTime,
    encounter_id: u64,
    encounter_name: String,
    difficulty: u32,
    group_size: u32,
    instance_id: u64,

    units: Vec<UnitAccum>,
    index_of: HashMap<String, usize>,
    logger: Option<(String, String)>,

    // unit index -> step -> (x, y, hp_pct), kept only as "has a sample this step" via last-step tracking
    track_last_step: HashMap<usize, u64>,
    tracks: HashMap<usize, Vec<TrackRow>>,
    hp_last_step: HashMap<usize, u64>,
    hp_samples: HashMap<usize, Vec<(u64, f64)>>,

    last_hit_on: HashMap<usize, LastHit>,
    recap_buf: HashMap<usize, Vec<RecapRow>>,
    deaths: Vec<Death>,

    damage_taken_rows: HashMap<(usize, u64), DamageTaken>,
    open_debuffs: HashMap<(usize, u64), OpenDebuff>,
    debuff_rows: HashMap<(usize, u64), DebuffUptime>,
    enemy_casts: Vec<EnemyCast>,
    interrupts: Vec<Interrupt>,
    dispels: Vec<Dispel>,

    recent_swings: Vec<(i64, Option<String>, Option<String>, i64)>, // (ms, src, dst, amount)

    events_parsed: u64,
}

/// The handful of fields `ENCOUNTER_START` carries, bundled so [`PullBuilder::new`] stays under clippy's
/// argument-count limit.
pub struct EncounterInfo {
    pub id: u64,
    pub name: String,
    pub difficulty: u32,
    pub group_size: u32,
    pub instance_id: u64,
}

impl PullBuilder {
    pub fn new(
        companion_version: String,
        log_file: String,
        zone: Option<String>,
        started_at_log: NaiveDateTime,
        encounter: EncounterInfo,
    ) -> Self {
        Self {
            companion_version,
            log_file,
            build: None,
            zone,
            started_at_log,
            encounter_id: encounter.id,
            encounter_name: encounter.name,
            difficulty: encounter.difficulty,
            group_size: encounter.group_size,
            instance_id: encounter.instance_id,
            units: Vec::new(),
            index_of: HashMap::new(),
            logger: None,
            track_last_step: HashMap::new(),
            tracks: HashMap::new(),
            hp_last_step: HashMap::new(),
            hp_samples: HashMap::new(),
            last_hit_on: HashMap::new(),
            recap_buf: HashMap::new(),
            deaths: Vec::new(),
            damage_taken_rows: HashMap::new(),
            open_debuffs: HashMap::new(),
            debuff_rows: HashMap::new(),
            enemy_casts: Vec::new(),
            interrupts: Vec::new(),
            dispels: Vec::new(),
            recent_swings: Vec::new(),
            events_parsed: 0,
        }
    }

    pub fn set_build(&mut self, build: Option<String>) {
        if build.is_some() {
            self.build = build;
        }
    }

    pub fn set_zone_if_unset(&mut self, zone: Option<String>) {
        if self.zone.is_none() {
            self.zone = zone;
        }
    }

    fn ms_since_start(&self, ts: NaiveDateTime) -> i64 {
        (ts - self.started_at_log).num_milliseconds()
    }

    fn register(&mut self, guid: &str, name: Option<&str>, flags: u32) -> usize {
        // Later events can lose a despawned unit's name. Keep the last real name for its GUID.
        let name = name.filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("unknown"));
        if self.logger.is_none()
            && flags & types::flags::MINE != 0
            && types::is_player_type(flags)
            && let Some(name) = name
        {
            self.logger = Some((guid.to_owned(), player_short_name(name)));
        }
        if let Some(&idx) = self.index_of.get(guid) {
            let unit = &mut self.units[idx];
            if let Some(name) = name {
                unit.name = name.to_owned();
            }
            unit.flags |= flags;
            return idx;
        }
        let idx = self.units.len();
        self.units.push(UnitAccum {
            guid: guid.to_owned(),
            name: name.unwrap_or_default().to_owned(),
            flags,
            npc_id: npc_id_from_guid(guid),
            ..Default::default()
        });
        self.index_of.insert(guid.to_owned(), idx);
        idx
    }

    fn apply_advanced(&mut self, idx_hint: Option<usize>, adv: &Advanced, t_ms: i64) {
        let Some(info_guid) = &adv.info_guid else { return };
        let idx = match idx_hint {
            Some(idx) if self.units.get(idx).is_some_and(|u| &u.guid == info_guid) => idx,
            _ => *self.index_of.entry(info_guid.clone()).or_insert_with(|| {
                let idx = self.units.len();
                self.units.push(UnitAccum {
                    guid: info_guid.clone(),
                    npc_id: npc_id_from_guid(info_guid),
                    ..Default::default()
                });
                idx
            }),
        };
        if adv.max_hp > 0 {
            self.units[idx].max_hp = self.units[idx].max_hp.max(adv.max_hp as u64);
        }
        if let Some(owner) = &adv.owner_guid {
            self.units[idx].owner_guid.get_or_insert_with(|| owner.clone());
        }
        let hp_pct = if adv.max_hp > 0 {
            (adv.cur_hp as f64 / adv.max_hp as f64 * 100.0).clamp(0.0, 100.0)
        } else {
            100.0
        };
        let hp_pct = round1(hp_pct);
        self.units[idx].last_hp_pct = Some(hp_pct);
        self.units[idx].last_pos = Some((round1(adv.pos_x), round1(adv.pos_y)));

        if t_ms >= 0 {
            let t = t_ms as u64;
            let step = (t / TRACK_STEP_MS) * TRACK_STEP_MS;
            if self.track_last_step.get(&idx) != Some(&step) {
                self.track_last_step.insert(idx, step);
                self.tracks.entry(idx).or_default().push((
                    step,
                    round1(adv.pos_x),
                    round1(adv.pos_y),
                    hp_pct,
                    adv.ui_map_id,
                ));
            }
            let hp_step = (t / BOSS_HP_STEP_MS) * BOSS_HP_STEP_MS;
            if self.hp_last_step.get(&idx) != Some(&hp_step) {
                self.hp_last_step.insert(idx, hp_step);
                self.hp_samples.entry(idx).or_default().push((hp_step, hp_pct));
            }
        }
    }

    /// Feed one event inside the segment window. Call for every event, including the END's 2s tail.
    pub fn on_event(&mut self, event: &Event) {
        self.events_parsed += 1;
        let t_ms = self.ms_since_start(event.ts);
        match &event.kind {
            EventKind::Header { build, .. } => self.set_build(build.clone()),
            EventKind::ZoneChange { zone_name, .. } => self.set_zone_if_unset(zone_name.clone()),
            EventKind::CombatantInfo { guid, spec, ilvl } => {
                let idx = self.register(guid, None, 0);
                let unit = &mut self.units[idx];
                if spec.is_some() {
                    unit.spec = *spec;
                }
                if ilvl.is_some() {
                    unit.ilvl = *ilvl;
                }
            }
            EventKind::UnitDied { base } => self.on_unit_died(base, t_ms),
            EventKind::Summon { base } => {
                // Totems initially have NPC flags. Their periodic heals report the recipient's
                // advanced block, so we may never see an owner GUID on a later event.
                if types::is_group(base.src_flags)
                    && let (Some(src), Some(dst)) = (&base.src_guid, &base.dst_guid)
                    && src != dst
                    && !types::is_player_type(base.dst_flags)
                {
                    self.register(src, base.src_name.as_deref(), base.src_flags);
                    let idx = self.register(dst, base.dst_name.as_deref(), base.dst_flags);
                    self.units[idx].owner_guid.get_or_insert_with(|| src.clone());
                }
            }
            EventKind::Damage { base, spell, adv, amount, overkill, raw } => {
                self.on_damage(base, spell, adv.as_ref(), *amount, *overkill, raw, t_ms)
            }
            EventKind::Heal { base, adv, amount, overhealing, .. } => {
                self.on_heal(base, adv.as_ref(), *amount, *overhealing, t_ms)
            }
            EventKind::CastStart { base, spell } => self.on_cast(base, spell, "start", t_ms),
            EventKind::CastSuccess { base, spell, adv } => {
                self.on_cast(base, spell, "success", t_ms);
                if let Some(adv) = adv {
                    let src_idx = base
                        .src_guid
                        .as_ref()
                        .map(|g| self.register(g, base.src_name.as_deref(), base.src_flags));
                    self.apply_advanced(src_idx, adv, t_ms);
                }
            }
            EventKind::Interrupt { base, spell, extra_spell_id, extra_spell_name } => {
                self.on_interrupt(base, spell, *extra_spell_id, extra_spell_name, t_ms)
            }
            EventKind::Dispel { base, spell, extra_spell_id, extra_spell_name } => {
                self.on_dispel(base, spell, *extra_spell_id, extra_spell_name, t_ms)
            }
            EventKind::AuraApplied { base, spell, aura_type } => {
                self.on_aura(base, spell, aura_type, true, t_ms)
            }
            EventKind::AuraRemoved { base, spell, aura_type } => {
                self.on_aura(base, spell, aura_type, false, t_ms)
            }
            EventKind::EncounterStart { .. }
            | EventKind::EncounterEnd { .. }
            | EventKind::Ignored => {}
        }
    }

    fn on_unit_died(&mut self, base: &Base, t_ms: i64) {
        let Some(dst_guid) = &base.dst_guid else { return };
        let idx = self.register(dst_guid, base.dst_name.as_deref(), base.dst_flags);
        if !types::is_group(self.units[idx].flags) {
            return; // only group members' deaths are reported
        }
        let t = t_ms.max(0) as u64;
        let (x, y) = self.units[idx].last_pos.unwrap_or((0.0, 0.0));
        // The log writes overkill -1 for a hit that didn't overkill (and the last hit logged before a death often
        // didn't: the killing one can go unlogged). The site takes 0 or more, and rejected a whole pull over a -1.
        let killing_blow = match self.last_hit_on.get(&idx) {
            Some(hit) => KillingBlow {
                source: hit.source,
                spell_id: hit.spell_id,
                spell: hit.spell_name.clone(),
                amount: hit.amount,
                overkill: hit.overkill.max(0),
            },
            None => KillingBlow {
                source: idx,
                spell_id: 0,
                spell: "Unknown".to_owned(),
                amount: 0,
                overkill: 0,
            },
        };
        let window_start = t.saturating_sub(RECAP_WINDOW_MS);
        let recap: Vec<RecapRow> = self
            .recap_buf
            .get(&idx)
            .map(|rows| {
                let mut recent: Vec<RecapRow> = rows
                    .iter()
                    .filter(|r| r.t >= window_start && r.t < t)
                    .rev()
                    .take(RECAP_MAX_ROWS)
                    .cloned()
                    .collect();
                recent.reverse();
                recent
            })
            .unwrap_or_default();
        self.deaths.push(Death { unit: idx, t, x, y, killing_blow, recap });
    }

    #[allow(clippy::too_many_arguments)]
    fn on_damage(
        &mut self,
        base: &Base,
        spell: &types::SpellInfo,
        adv: Option<&Advanced>,
        amount: i64,
        overkill: i64,
        raw: &str,
        t_ms: i64,
    ) {
        let src_idx = base
            .src_guid
            .as_ref()
            .map(|g| self.register(g, base.src_name.as_deref(), base.src_flags));
        let dst_idx = base
            .dst_guid
            .as_ref()
            .map(|g| self.register(g, base.dst_name.as_deref(), base.dst_flags));

        if raw.starts_with("SWING") {
            let t = t_ms;
            if raw == "SWING_DAMAGE_LANDED" {
                let is_twin = self.recent_swings.iter().rposition(|(ts, src, dst, amt)| {
                    (t - ts).abs() <= SWING_TWIN_WINDOW_MS
                        && src == &base.src_guid
                        && dst == &base.dst_guid
                        && *amt == amount
                });
                if let Some(pos) = is_twin {
                    self.recent_swings.remove(pos);
                    return; // twin of an already-counted SWING_DAMAGE: don't double count
                }
            } else {
                self.recent_swings.push((t, base.src_guid.clone(), base.dst_guid.clone(), amount));
                if self.recent_swings.len() > 128 {
                    self.recent_swings.remove(0);
                }
            }
        }

        if let Some(adv) = adv {
            self.apply_advanced(
                if adv.info_guid.as_ref() == base.src_guid.as_ref() { src_idx } else { dst_idx },
                adv,
                t_ms,
            );
        }

        if let Some(src) = src_idx {
            self.units[src].damage_done += amount;
        }
        if let Some(dst) = dst_idx {
            self.units[dst].damage_taken_total += amount;
            if amount > 0 {
                self.last_hit_on.insert(
                    dst,
                    LastHit {
                        source: src_idx.unwrap_or(dst),
                        spell_id: spell.id,
                        spell_name: spell.name.clone(),
                        amount,
                        overkill,
                    },
                );
            }
            let hp_pct = self.units[dst].last_hp_pct.unwrap_or(0.0);
            if types::is_group(self.units[dst].flags) {
                self.push_recap(
                    dst,
                    RecapRow {
                        t: t_ms.max(0) as u64,
                        kind: "damage".to_owned(),
                        source: src_idx.unwrap_or(dst),
                        spell_id: spell.id,
                        spell: spell.name.clone(),
                        amount,
                        hp_pct,
                    },
                );
                let src_group = src_idx.is_some_and(|i| types::is_group(self.units[i].flags));
                if !src_group {
                    let key = (dst, spell.id);
                    let row = self.damage_taken_rows.entry(key).or_insert_with(|| DamageTaken {
                        unit: dst,
                        spell_id: spell.id,
                        spell: spell.name.clone(),
                        source_npc_id: src_idx.and_then(|i| self.units[i].npc_id),
                        hits: 0,
                        amount: 0,
                    });
                    row.hits += 1;
                    row.amount += amount;
                }
            }
        }
    }

    fn push_recap(&mut self, unit_idx: usize, row: RecapRow) {
        let buf = self.recap_buf.entry(unit_idx).or_default();
        buf.push(row);
        if buf.len() > RECAP_BUFFER_CAP {
            buf.remove(0);
        }
    }

    fn on_heal(
        &mut self,
        base: &Base,
        adv: Option<&Advanced>,
        amount: i64,
        overhealing: i64,
        t_ms: i64,
    ) {
        let src_idx = base
            .src_guid
            .as_ref()
            .map(|g| self.register(g, base.src_name.as_deref(), base.src_flags));
        let dst_idx = base
            .dst_guid
            .as_ref()
            .map(|g| self.register(g, base.dst_name.as_deref(), base.dst_flags));
        if let Some(adv) = adv {
            self.apply_advanced(
                if adv.info_guid.as_ref() == base.src_guid.as_ref() { src_idx } else { dst_idx },
                adv,
                t_ms,
            );
        }
        if let Some(src) = src_idx {
            self.units[src].healing_done += amount;
            self.units[src].overhealing += overhealing;
        }
    }

    fn on_cast(&mut self, base: &Base, spell: &types::SpellInfo, event_name: &str, t_ms: i64) {
        let Some(src_guid) = &base.src_guid else { return };
        let src_idx = self.register(src_guid, base.src_name.as_deref(), base.src_flags);
        if !types::is_hostile(self.units[src_idx].flags) {
            return; // enemy_casts: boss/npc casts only
        }
        if self.enemy_casts.len() >= ENEMY_CAST_CAP {
            return;
        }
        let target = base
            .dst_guid
            .as_ref()
            .map(|g| self.register(g, base.dst_name.as_deref(), base.dst_flags));
        self.enemy_casts.push(EnemyCast {
            t: t_ms.max(0) as u64,
            source: src_idx,
            event: event_name.to_owned(),
            spell_id: spell.id,
            spell: spell.name.clone(),
            target,
        });
    }

    fn on_interrupt(
        &mut self,
        base: &Base,
        spell: &types::SpellInfo,
        extra_id: u64,
        extra_name: &str,
        t_ms: i64,
    ) {
        let (Some(src_guid), Some(dst_guid)) = (&base.src_guid, &base.dst_guid) else { return };
        let src_idx = self.register(src_guid, base.src_name.as_deref(), base.src_flags);
        let dst_idx = self.register(dst_guid, base.dst_name.as_deref(), base.dst_flags);
        self.interrupts.push(Interrupt {
            t: t_ms.max(0) as u64,
            source: src_idx,
            target: dst_idx,
            spell_id: spell.id,
            spell: spell.name.clone(),
            extra_spell_id: extra_id,
            extra_spell: extra_name.to_owned(),
        });
    }

    fn on_dispel(
        &mut self,
        base: &Base,
        spell: &types::SpellInfo,
        extra_id: u64,
        extra_name: &str,
        t_ms: i64,
    ) {
        let (Some(src_guid), Some(dst_guid)) = (&base.src_guid, &base.dst_guid) else { return };
        let src_idx = self.register(src_guid, base.src_name.as_deref(), base.src_flags);
        let dst_idx = self.register(dst_guid, base.dst_name.as_deref(), base.dst_flags);
        self.dispels.push(Dispel {
            t: t_ms.max(0) as u64,
            source: src_idx,
            target: dst_idx,
            spell_id: spell.id,
            spell: spell.name.clone(),
            extra_spell_id: extra_id,
            extra_spell: extra_name.to_owned(),
        });
    }

    fn on_aura(
        &mut self,
        base: &Base,
        spell: &types::SpellInfo,
        aura_type: &str,
        applied: bool,
        t_ms: i64,
    ) {
        if aura_type != "DEBUFF" {
            return;
        }
        let (Some(src_guid), Some(dst_guid)) = (&base.src_guid, &base.dst_guid) else { return };
        let src_idx = self.register(src_guid, base.src_name.as_deref(), base.src_flags);
        let dst_idx = self.register(dst_guid, base.dst_name.as_deref(), base.dst_flags);
        if !types::is_hostile(self.units[src_idx].flags)
            || !types::is_group(self.units[dst_idx].flags)
        {
            return; // hostile-applied, on members only
        }
        let t = t_ms.max(0) as u64;
        let key = (dst_idx, spell.id);
        if applied {
            let entry = self.open_debuffs.entry(key).or_insert(OpenDebuff {
                applied_at_ms: t,
                count: 0,
                uptime_ms: 0,
            });
            entry.applied_at_ms = t;
            entry.count += 1;
        } else if let Some(open) = self.open_debuffs.get_mut(&key) {
            open.uptime_ms += t.saturating_sub(open.applied_at_ms);
            let row = self.debuff_rows.entry(key).or_insert_with(|| DebuffUptime {
                unit: dst_idx,
                spell_id: spell.id,
                spell: spell.name.clone(),
                count: 0,
                uptime_ms: 0,
            });
            row.count = open.count;
            row.uptime_ms = open.uptime_ms;
            self.open_debuffs.remove(&key);
        }
    }

    /// Finalize at segment close. `end_log_ts` is the last event time (END, or the silence/watchdog cutoff);
    /// `success`/`fight_ms` come from ENCOUNTER_END when seen, else are inferred by the caller.
    pub fn finish(
        mut self,
        tz: &chrono::Local,
        success: bool,
        fight_ms: u64,
        ended_at_log: NaiveDateTime,
    ) -> PullSummary {
        // Close any debuffs still active at fight end.
        let end_t = fight_ms;
        for (key, open) in std::mem::take(&mut self.open_debuffs) {
            let uptime = open.uptime_ms + end_t.saturating_sub(open.applied_at_ms);
            let row = self.debuff_rows.entry(key).or_insert_with(|| DebuffUptime {
                unit: key.0,
                spell_id: key.1,
                spell: String::new(),
                count: 0,
                uptime_ms: 0,
            });
            row.count = open.count;
            row.uptime_ms = uptime;
        }

        let kinds = self.classify_units();
        let keep = self.decide_keep(&kinds);
        let mut old_to_new = vec![None; self.units.len()];
        let mut new_len = 0;
        for (i, k) in keep.iter().enumerate() {
            if *k {
                old_to_new[i] = Some(new_len);
                new_len += 1;
            }
        }

        let units_json: Vec<Unit> = (0..self.units.len())
            .filter(|i| keep[*i])
            .map(|i| self.build_unit_json(i, kinds[i], &old_to_new))
            .collect();

        let tracks_units: BTreeMap<String, Vec<TrackRow>> = self
            .tracks
            .into_iter()
            .filter_map(|(old, pts)| old_to_new[old].map(|new| (new.to_string(), pts)))
            .collect();

        let deaths: Vec<Death> = self
            .deaths
            .into_iter()
            .filter_map(|mut d| {
                let unit = old_to_new[d.unit]?;
                let source = old_to_new[d.killing_blow.source].unwrap_or(unit);
                d.unit = unit;
                d.killing_blow.source = source;
                d.recap.retain_mut(|r| {
                    if let Some(new_src) = old_to_new[r.source] {
                        r.source = new_src;
                        true
                    } else {
                        false
                    }
                });
                Some(d)
            })
            .collect();

        let damage_taken: Vec<DamageTaken> = self
            .damage_taken_rows
            .into_values()
            .filter_map(|mut r| {
                r.unit = old_to_new[r.unit]?;
                Some(r)
            })
            .collect();

        let debuffs: Vec<DebuffUptime> = self
            .debuff_rows
            .into_values()
            .filter_map(|mut r| {
                r.unit = old_to_new[r.unit]?;
                Some(r)
            })
            .collect();

        let enemy_casts: Vec<EnemyCast> = self
            .enemy_casts
            .into_iter()
            .filter_map(|mut c| {
                c.source = old_to_new[c.source]?;
                c.target = c.target.and_then(|t| old_to_new[t]);
                Some(c)
            })
            .collect();

        let interrupts: Vec<Interrupt> = self
            .interrupts
            .into_iter()
            .filter_map(|mut r| {
                r.source = old_to_new[r.source]?;
                r.target = old_to_new[r.target]?;
                Some(r)
            })
            .collect();

        let dispels: Vec<Dispel> = self
            .dispels
            .into_iter()
            .filter_map(|mut r| {
                r.source = old_to_new[r.source]?;
                r.target = old_to_new[r.target]?;
                Some(r)
            })
            .collect();

        let totals: Vec<UnitTotals> = (0..self.units.len())
            .filter(|i| matches!(kinds[*i], UnitKind::Player | UnitKind::Pet) && keep[*i])
            .map(|i| UnitTotals {
                unit: old_to_new[i].unwrap(),
                damage_done: self.units[i].damage_done,
                healing_done: self.units[i].healing_done,
                overhealing: self.units[i].overhealing,
                damage_taken: self.units[i].damage_taken_total,
            })
            .collect();

        let primary_boss_old = (0..self.units.len())
            .filter(|i| kinds[*i] == UnitKind::Boss)
            .max_by_key(|i| self.units[*i].max_hp);
        let boss_hp: Vec<(u64, f64)> =
            primary_boss_old.and_then(|i| self.hp_samples.get(&i).cloned()).unwrap_or_default();

        let boss_hp_pct_end = if success {
            Some(0.0)
        } else {
            (0..self.units.len())
                .filter(|i| kinds[*i] == UnitKind::Boss)
                .filter_map(|i| self.units[i].last_hp_pct)
                .fold(None::<f64>, |acc, v| Some(acc.map_or(v, |m: f64| m.min(v))))
        };

        let started_at = local_to_utc(tz, self.started_at_log);
        let ended_at = local_to_utc(tz, ended_at_log);
        let (logger_guid, logger_name) = self.logger.unwrap_or_default();

        PullSummary {
            v: 1,
            source: Source {
                companion_version: self.companion_version,
                log_file: self.log_file,
                build: self.build.unwrap_or_default(),
                logger: Logger { guid: logger_guid, name: logger_name },
            },
            encounter: Encounter {
                id: self.encounter_id,
                name: self.encounter_name,
                difficulty: self.difficulty,
                group_size: self.group_size,
                instance_id: self.instance_id,
                zone: self.zone.unwrap_or_default(),
                success,
                fight_ms,
            },
            started_at,
            ended_at,
            boss_hp_pct_end,
            units: units_json,
            tracks: Tracks { step_ms: TRACK_STEP_MS, units: tracks_units },
            deaths,
            damage_taken,
            debuffs,
            enemy_casts,
            interrupts,
            dispels,
            totals,
            boss_hp,
            events_parsed: self.events_parsed,
        }
    }

    fn classify_units(&self) -> Vec<UnitKind> {
        let max_hostile_hp = self
            .units
            .iter()
            .filter(|u| types::is_hostile(u.flags))
            .map(|u| u.max_hp)
            .max()
            .unwrap_or(0);
        self.units
            .iter()
            .map(|u| {
                let group_owned = u
                    .owner_guid
                    .as_ref()
                    .and_then(|g| self.index_of.get(g))
                    .is_some_and(|&i| types::is_group(self.units[i].flags));
                if group_owned && !types::is_player_type(u.flags) {
                    UnitKind::Pet
                } else if types::is_group(u.flags) {
                    if types::is_pet_or_guardian(u.flags) {
                        UnitKind::Pet
                    } else {
                        UnitKind::Player
                    }
                } else if types::is_hostile(u.flags) {
                    if u.max_hp == max_hostile_hp && max_hostile_hp > 0
                        || u.name == self.encounter_name
                    {
                        UnitKind::Boss
                    } else {
                        UnitKind::Npc
                    }
                } else {
                    UnitKind::Npc
                }
            })
            .collect()
    }

    fn decide_keep(&self, kinds: &[UnitKind]) -> Vec<bool> {
        let mut keep = vec![false; self.units.len()];
        let mut npc_indices: Vec<usize> = Vec::new();
        for (i, k) in kinds.iter().enumerate() {
            match k {
                UnitKind::Player | UnitKind::Pet | UnitKind::Boss => keep[i] = true,
                UnitKind::Npc => npc_indices.push(i),
            }
        }
        npc_indices.sort_by_key(|&i| std::cmp::Reverse(self.units[i].damage_taken_total));
        for &i in npc_indices.iter().take(NPC_CAP) {
            keep[i] = true;
        }
        keep
    }

    fn build_unit_json(
        &self,
        old_idx: usize,
        kind: UnitKind,
        old_to_new: &[Option<usize>],
    ) -> Unit {
        let u = &self.units[old_idx];
        let name = if u.name.is_empty() {
            u.guid.clone()
        } else {
            player_short_name_if_player(kind, &u.name)
        };
        let owner =
            u.owner_guid.as_ref().and_then(|g| self.index_of.get(g)).and_then(|&i| old_to_new[i]);
        Unit {
            guid: u.guid.clone(),
            name,
            kind,
            spec_id: if kind == UnitKind::Player { u.spec } else { None },
            ilvl: if kind == UnitKind::Player { u.ilvl.map(round1) } else { None },
            max_hp: if matches!(kind, UnitKind::Player | UnitKind::Boss | UnitKind::Npc)
                && u.max_hp > 0
            {
                Some(u.max_hp)
            } else {
                None
            },
            owner: if kind == UnitKind::Pet { owner } else { None },
            npc_id: if matches!(kind, UnitKind::Boss | UnitKind::Npc) { u.npc_id } else { None },
        }
    }
}

fn player_short_name_if_player(kind: UnitKind, name: &str) -> String {
    if kind == UnitKind::Player { player_short_name(name) } else { name.to_owned() }
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

/// The local wall-clock stamp (no timezone in the log) read in the OS's local timezone, converted to UTC.
/// An ambiguous (DST fold) or nonexistent (DST gap) local time falls back to the earliest valid interpretation.
fn local_to_utc(tz: &chrono::Local, naive: NaiveDateTime) -> DateTime<Utc> {
    use chrono::offset::LocalResult;
    match tz.from_local_datetime(&naive) {
        LocalResult::Single(dt) => dt.with_timezone(&Utc),
        LocalResult::Ambiguous(a, _) => a.with_timezone(&Utc),
        LocalResult::None => Utc.from_utc_datetime(&naive),
    }
}
