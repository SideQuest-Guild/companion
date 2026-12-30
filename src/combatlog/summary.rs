//! Builds a [`PullSummary`] from a stream of parsed [`Event`]s for one encounter, without holding the
//! fight's raw lines: every event updates small running per-unit accumulators, and the few row lists
//! (deaths, casts, interrupts, ...) are capped per the contract as they're collected.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap, HashMap};

use chrono::{DateTime, NaiveDateTime, TimeZone, Utc};

use super::parser::{npc_id_from_guid, player_short_name, player_surname};
use super::types::{
    self, Advanced, Base, DamageHit, DamageHits, DamageTaken, Death, DebuffUptime, DebuffWindow,
    Dispel, Encounter, EnemyCast, Event, EventKind, GearRow, Interrupt, KillingBlow, Logger,
    PlayerCast, PullSummary, RecapRow, Source, TalentRow, Timeline, TrackRow, Tracks, Unit,
    UnitKind, UnitTotals,
};

const TRACK_STEP_MS: u64 = 500;
const BOSS_HP_STEP_MS: u64 = 1000;
const RECAP_WINDOW_MS: u64 = 10_000;
const RECAP_MAX_ROWS: usize = 15;
const RECAP_BUFFER_CAP: usize = 64;
const ENEMY_CAST_CAP: usize = 2000;
const NPC_CAP: usize = 40;
/// Hardest-hits retention cap for `damage_hits`: generous enough to cover any real pull's incoming hits,
/// small enough to bound memory and upload size regardless of fight length.
const DAMAGE_HIT_CAP: usize = 4096;
/// Retention cap for `debuff_windows`: unlike `damage_hits` this is a plain truncation (application order),
/// not a top-K heap, since there's no "hardest" to rank windows by; `debuffs`' aggregate counts and uptime
/// are computed independently and stay complete past the cap.
const DEBUFF_WINDOW_CAP: usize = 4096;
/// Retention cap for `player_casts` per the contract: beyond this, `player_casts_truncated` is set instead
/// of growing the row further.
const PLAYER_CAST_CAP: usize = 16_384;
/// The most `units[].buffs` the site takes.
const BUFF_CAP: usize = 128;
const TIMELINE_STEP_MS: u64 = 1000;
/// Two hours of `timeline` steps, the most the site takes. Anything later is left off the graph.
const TIMELINE_CAP: usize = 7200;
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
    talents: Option<Vec<TalentRow>>,
    gear: Option<Vec<GearRow>>,
    buffs: Option<Vec<u32>>,
    npc_id: Option<u64>,
    last_pos: Option<(f64, f64)>,
    last_hp_pct: Option<f64>,
    damage_done: i64,
    damage_taken_total: i64,
    mitigation: types::Mitigation,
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

/// Per-`(unit, spell_id)` running state for the `debuffs` aggregate, kept for the whole fight (never
/// reset on close, unlike the old per-window-only tracking it replaces) so repeated applications
/// accumulate `count`/`uptime_ms` correctly instead of overwriting them.
struct DebuffAccum {
    spell_name: String,
    /// `Some(t)` while the debuff is currently up (the open window's start); `None` once closed.
    open_since_ms: Option<u64>,
    count: u32,
    uptime_ms: u64,
}

/// One retained candidate in the `damage_hits` min-heap, ordered by `amount` (ties broken by arrival order
/// so the heap behaves like a stable bounded top-K). `hit`'s `unit`/`source` are old (pre-remap) indices.
#[derive(Clone)]
struct HitEntry {
    amount: i64,
    seq: u64,
    hit: DamageHit,
}

impl PartialEq for HitEntry {
    fn eq(&self, other: &Self) -> bool {
        self.amount == other.amount && self.seq == other.seq
    }
}
impl Eq for HitEntry {}
impl PartialOrd for HitEntry {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for HitEntry {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.amount.cmp(&other.amount).then(self.seq.cmp(&other.seq))
    }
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
    debuff_accum: HashMap<(usize, u64), DebuffAccum>,
    debuff_windows: Vec<DebuffWindow>,
    /// Index into `debuff_windows` of the currently open window for a `(unit, spell_id)` key, if any; absent
    /// once closed, and never recorded past [`DEBUFF_WINDOW_CAP`] (that window's close is then a no-op here).
    open_window_idx: HashMap<(usize, u64), usize>,
    enemy_casts: Vec<EnemyCast>,
    interrupts: Vec<Interrupt>,
    dispels: Vec<Dispel>,

    recent_swings: Vec<(i64, Option<String>, Option<String>, i64)>, // (ms, src, dst, amount)

    damage_hits_total: u64,
    damage_hits_heap: BinaryHeap<Reverse<HitEntry>>,

    player_casts: Vec<PlayerCast>,
    player_casts_truncated: bool,

    /// Pickup-run scope, captured once at `ENCOUNTER_START` by [`Self::set_pug`] and carried unchanged into
    /// `finish`'s `PullSummary.pug`. `false` (the default) means an ordinary guild pull.
    pug: bool,

    /// Buffs seen going up on group members before the pull and not coming off, by player GUID.
    buffs_before: HashMap<String, Vec<u32>>,

    /// Group totals per [`TIMELINE_STEP_MS`]: damage done, healing done, damage taken.
    timeline: Vec<[u64; 3]>,

    events_parsed: u64,
}

/// Which of [`PullBuilder::timeline`]'s three totals an amount belongs to.
#[derive(Clone, Copy)]
enum Series {
    DamageDone,
    HealingDone,
    DamageTaken,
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
            debuff_accum: HashMap::new(),
            debuff_windows: Vec::new(),
            open_window_idx: HashMap::new(),
            enemy_casts: Vec::new(),
            interrupts: Vec::new(),
            dispels: Vec::new(),
            recent_swings: Vec::new(),
            damage_hits_total: 0,
            damage_hits_heap: BinaryHeap::new(),
            player_casts: Vec::new(),
            player_casts_truncated: false,
            pug: false,
            buffs_before: HashMap::new(),
            timeline: Vec::new(),
            events_parsed: 0,
        }
    }

    /// Marks this pull as an opt-in pickup-run upload. Call once, right after [`Self::new`], before any
    /// event is fed: scope is fixed for the lifetime of the open encounter, per the pull-review contract.
    pub fn set_pug(&mut self, pug: bool) {
        self.pug = pug;
    }

    /// The game's own pull-start list leaves some elixirs and flasks out, so [`Self::finish`] adds these to it.
    pub fn set_buffs_before(&mut self, buffs: HashMap<String, Vec<u32>>) {
        self.buffs_before = buffs;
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
            EventKind::CombatantInfo { guid, spec, ilvl, talents, gear, buffs } => {
                let idx = self.register(guid, None, 0);
                let unit = &mut self.units[idx];
                if spec.is_some() {
                    unit.spec = *spec;
                }
                if ilvl.is_some() {
                    unit.ilvl = *ilvl;
                }
                if !talents.is_empty() {
                    unit.talents = Some(talents.clone());
                }
                if !gear.is_empty() {
                    unit.gear = Some(gear.clone());
                }
                if buffs.is_some() {
                    unit.buffs = buffs.clone();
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
            EventKind::Damage { base, spell, adv, amount, overkill, mitigation, raw } => self
                .on_damage(base, spell, adv.as_ref(), *amount, *overkill, *mitigation, raw, t_ms),
            EventKind::Heal { base, adv, amount, overhealing, .. } => {
                self.on_heal(base, adv.as_ref(), *amount, *overhealing, t_ms)
            }
            EventKind::CastStart { base, spell } => self.on_cast(base, spell, "start", t_ms),
            EventKind::CastSuccess { base, spell, adv } => {
                self.on_cast(base, spell, "success", t_ms);
                self.on_player_cast(base, spell, t_ms);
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
            EventKind::AuraApplied { base, spell, aura_type, dose } => {
                self.on_aura_applied(base, spell, aura_type, *dose, t_ms)
            }
            EventKind::AuraRefresh { base, spell, aura_type } => {
                self.on_aura_refresh(base, spell, aura_type, t_ms)
            }
            EventKind::AuraRemoved { base, spell, aura_type, dose } => {
                self.on_aura_removed(base, spell, aura_type, *dose, t_ms)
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
        // Death ends every debuff still on this unit, not just whichever one gets credited as the killing
        // blow -- without this they'd stay open past this unit's last real event and close only via the
        // fight-end fallback, with the wrong (much longer) uptime.
        let open_on_unit: Vec<(usize, u64)> = self
            .debuff_accum
            .iter()
            .filter(|(key, acc)| key.0 == idx && acc.open_since_ms.is_some())
            .map(|(key, _)| *key)
            .collect();
        for key in open_on_unit {
            self.close_debuff_window(key, t);
        }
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
        mitigation: types::Mitigation,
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

        let from_group = src_idx.is_some_and(|i| types::is_group(self.units[i].flags));
        let to_group = dst_idx.is_some_and(|i| types::is_group(self.units[i].flags));
        // Hitting a charmed raider, or being the charmed one, isn't damage worth crediting.
        if let Some(src) = src_idx
            && !(from_group && to_group)
        {
            self.units[src].damage_done += amount;
        }
        if from_group && !to_group {
            self.add_to_timeline(Series::DamageDone, amount, t_ms);
        } else if to_group && !from_group {
            self.add_to_timeline(Series::DamageTaken, amount, t_ms);
        }
        if let Some(dst) = dst_idx {
            self.units[dst].damage_taken_total += amount;
            let total = &mut self.units[dst].mitigation;
            total.blocked += mitigation.blocked;
            total.resisted += mitigation.resisted;
            total.absorbed += mitigation.absorbed;
            total.melee_hits += mitigation.melee_hits;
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
                if amount > 0 && types::is_player_type(self.units[dst].flags) {
                    self.record_damage_hit(dst, src_idx, spell.id, &spell.name, amount, t_ms);
                }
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

    /// Record one positive incoming hit for `damage_hits`: always counts toward `total`, and is kept in the
    /// bounded top-`DAMAGE_HIT_CAP` min-heap only if it's among the hardest seen so far. `unit`/`source` are
    /// old (pre-remap) indices, fixed up in [`PullBuilder::finish`]. `total` doubles as the insertion
    /// sequence (both need a per-hit monotonic counter, so one counter serves both); a rejected candidate's
    /// spell name is never cloned.
    fn record_damage_hit(
        &mut self,
        unit: usize,
        source: Option<usize>,
        spell_id: u64,
        spell_name: &str,
        amount: i64,
        t_ms: i64,
    ) {
        let seq = self.damage_hits_total;
        self.damage_hits_total += 1;
        if self.damage_hits_heap.len() >= DAMAGE_HIT_CAP {
            let keep = self.damage_hits_heap.peek().is_some_and(|Reverse(e)| amount > e.amount);
            if !keep {
                return;
            }
            self.damage_hits_heap.pop();
        }
        let hit = DamageHit {
            t: t_ms.max(0) as u64,
            unit,
            source,
            spell_id,
            spell: spell_name.to_owned(),
            amount,
        };
        self.damage_hits_heap.push(Reverse(HitEntry { amount, seq, hit }));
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
            if types::is_group(self.units[src].flags) {
                self.add_to_timeline(Series::HealingDone, amount, t_ms);
            }
        }
    }

    fn add_to_timeline(&mut self, series: Series, amount: i64, t_ms: i64) {
        let step = (t_ms.max(0) as u64 / TIMELINE_STEP_MS) as usize;
        if amount <= 0 || step >= TIMELINE_CAP {
            return;
        }
        if step >= self.timeline.len() {
            self.timeline.resize(step + 1, [0; 3]);
        }
        self.timeline[step][series as usize] += amount as u64;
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

    /// `player_casts`: every successful cast by a real player unit (not pets/NPCs, which `is_player_type`
    /// excludes), capped at [`PLAYER_CAST_CAP`]. `spell_id` 0 would be a malformed line, never a real spell;
    /// skipped rather than uploading a cast the contract's `spell_id > 0` bound would reject outright.
    fn on_player_cast(&mut self, base: &Base, spell: &types::SpellInfo, t_ms: i64) {
        if !(1..=i32::MAX as u64).contains(&spell.id)
            || spell.name.is_empty()
            || spell.name.chars().count() > 100
        {
            return;
        }
        let Some(src_guid) = &base.src_guid else { return };
        let src_idx = self.register(src_guid, base.src_name.as_deref(), base.src_flags);
        if !types::is_player_type(self.units[src_idx].flags) {
            return;
        }
        if self.player_casts.len() >= PLAYER_CAST_CAP {
            self.player_casts_truncated = true;
            return;
        }
        self.player_casts.push(PlayerCast {
            t: t_ms.max(0) as u64,
            unit: src_idx,
            spell_id: spell.id,
            spell: spell.name.clone(),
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
        // A dispel is a second, independent way a tracked debuff window can end: close it here too in case
        // the matching `SPELL_AURA_REMOVED` never arrives (or arrives out of order). No-op if nothing is
        // open for this unit/spell -- e.g. the dispelled spell was a buff, not a tracked hostile debuff.
        self.close_debuff_window((dst_idx, extra_id), t_ms.max(0) as u64);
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

    /// `src` hostile and `dst` a group member, both registered -- the only pairing `debuff_windows`/`debuffs`
    /// track. `None` for a buff, a debuff applied by a group member on an enemy, or a missing GUID.
    fn hostile_debuff_pair(&mut self, base: &Base) -> Option<(usize, usize)> {
        let (src_guid, dst_guid) = (base.src_guid.as_ref()?, base.dst_guid.as_ref()?);
        let src_idx = self.register(src_guid, base.src_name.as_deref(), base.src_flags);
        let dst_idx = self.register(dst_guid, base.dst_name.as_deref(), base.dst_flags);
        if !types::is_hostile(self.units[src_idx].flags)
            || !types::is_group(self.units[dst_idx].flags)
        {
            return None;
        }
        Some((src_idx, dst_idx))
    }

    /// Open a new debuff window (and bump the reapplication count) for `key`, unless the cap is already
    /// full -- the aggregate (`count`/`uptime_ms`) always keeps tracking regardless.
    fn open_debuff_window(&mut self, key: (usize, u64), spell_name: &str, t: u64) {
        let acc = self.debuff_accum.entry(key).or_insert_with(|| DebuffAccum {
            spell_name: spell_name.to_owned(),
            open_since_ms: None,
            count: 0,
            uptime_ms: 0,
        });
        acc.spell_name = spell_name.to_owned();
        acc.open_since_ms = Some(t);
        acc.count += 1;
        if self.debuff_windows.len() < DEBUFF_WINDOW_CAP {
            let idx = self.debuff_windows.len();
            self.debuff_windows.push(DebuffWindow {
                unit: key.0,
                spell_id: key.1,
                spell: spell_name.to_owned(),
                t,
                end: None,
            });
            self.open_window_idx.insert(key, idx);
        }
    }

    /// Close `key`'s open window (if any) at `t`, folding its elapsed time into the aggregate's `uptime_ms`.
    /// A no-op if nothing is open -- already closed, never opened in this segment, or past the window cap.
    fn close_debuff_window(&mut self, key: (usize, u64), t: u64) {
        let Some(acc) = self.debuff_accum.get_mut(&key) else { return };
        let Some(open_t) = acc.open_since_ms.take() else { return };
        acc.uptime_ms += t.saturating_sub(open_t);
        if let Some(idx) = self.open_window_idx.remove(&key) {
            self.debuff_windows[idx].end = Some(t);
        }
    }

    fn on_aura_applied(
        &mut self,
        base: &Base,
        spell: &types::SpellInfo,
        aura_type: &str,
        dose: bool,
        t_ms: i64,
    ) {
        if aura_type != "DEBUFF" {
            return;
        }
        let Some((_src_idx, dst_idx)) = self.hostile_debuff_pair(base) else { return };
        let t = t_ms.max(0) as u64;
        let key = (dst_idx, spell.id);
        if dose {
            // A stack added to an already-active debuff. If none is actually open (a defensive fallback for
            // a dose arriving without ever seeing the real application), treat it as that application;
            // otherwise the debuff is already tracked and this must not bump the count or touch the window.
            if !self.debuff_accum.get(&key).is_some_and(|a| a.open_since_ms.is_some()) {
                self.open_debuff_window(key, &spell.name, t);
            }
            return;
        }
        // A real (re)application. A window already open here means the log never emitted a `REMOVED` for
        // the previous instance (or it was a dose/broken event that intentionally left it open) -- close
        // the stale window at this same instant instead of losing it or extending it indefinitely.
        if self.debuff_accum.get(&key).is_some_and(|a| a.open_since_ms.is_some()) {
            self.close_debuff_window(key, t);
        }
        self.open_debuff_window(key, &spell.name, t);
    }

    fn on_aura_refresh(
        &mut self,
        base: &Base,
        spell: &types::SpellInfo,
        aura_type: &str,
        t_ms: i64,
    ) {
        if aura_type != "DEBUFF" {
            return;
        }
        let Some((_src_idx, dst_idx)) = self.hostile_debuff_pair(base) else { return };
        let key = (dst_idx, spell.id);
        // The same instance continuing: never splits or restarts the window. Only a defensive fallback for
        // a refresh with nothing open (the debuff was already up when the segment started) opens one.
        if !self.debuff_accum.get(&key).is_some_and(|a| a.open_since_ms.is_some()) {
            self.open_debuff_window(key, &spell.name, t_ms.max(0) as u64);
        }
    }

    fn on_aura_removed(
        &mut self,
        base: &Base,
        spell: &types::SpellInfo,
        aura_type: &str,
        dose: bool,
        t_ms: i64,
    ) {
        if aura_type != "DEBUFF" || dose {
            return; // a dose decrease leaves the debuff (and its window) up
        }
        let Some((_src_idx, dst_idx)) = self.hostile_debuff_pair(base) else { return };
        self.close_debuff_window((dst_idx, spell.id), t_ms.max(0) as u64);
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

        // Debuffs still open at fight end (`debuff_windows` leaves their `end` as `None`, an open interval)
        // still owe the aggregate their elapsed time up to the fight's close.
        let debuffs: Vec<DebuffUptime> = std::mem::take(&mut self.debuff_accum)
            .into_iter()
            .filter_map(|(key, mut acc)| {
                if let Some(open_t) = acc.open_since_ms.take() {
                    acc.uptime_ms += fight_ms.saturating_sub(open_t);
                }
                let unit = old_to_new[key.0]?;
                Some(DebuffUptime {
                    unit,
                    spell_id: key.1,
                    spell: acc.spell_name,
                    count: acc.count,
                    uptime_ms: acc.uptime_ms,
                })
            })
            .collect();

        let debuff_windows: Vec<DebuffWindow> = self
            .debuff_windows
            .into_iter()
            .filter_map(|mut w| {
                w.unit = old_to_new[w.unit]?;
                Some(w)
            })
            .collect();

        let mut damage_hits: Vec<(u64, DamageHit)> = self
            .damage_hits_heap
            .into_iter()
            .filter_map(|Reverse(entry)| {
                let mut hit = entry.hit;
                hit.unit = old_to_new[hit.unit]?;
                hit.source = hit.source.and_then(|s| old_to_new[s]);
                Some((entry.seq, hit))
            })
            .collect();
        // Sort by time, falling back to arrival order for same-millisecond hits: the heap's own iteration
        // order isn't chronological, so a `t`-only sort would leave equal-time ties in arbitrary order.
        damage_hits.sort_by_key(|(seq, h)| (h.t, *seq));
        let damage_hits = DamageHits {
            total: self.damage_hits_total,
            hits: damage_hits.into_iter().map(|(_, h)| h).collect(),
        };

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

        let mut player_casts = self.player_casts;
        player_casts.retain_mut(|cast| {
            let Some(index) = old_to_new[cast.unit] else { return false };
            if kinds[cast.unit] != UnitKind::Player {
                return false;
            }
            cast.unit = index;
            true
        });
        // The API requires chronological casts. Keep log order within a server tick.
        if !player_casts.is_sorted_by_key(|cast| cast.t) {
            player_casts.sort_by_key(|cast| cast.t);
        }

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
                mitigation: (kinds[i] == UnitKind::Player).then_some(self.units[i].mitigation),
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
            player_casts: Some(player_casts),
            player_casts_truncated: self.player_casts_truncated,
            damage_hits: Some(damage_hits),
            debuffs,
            debuff_windows: Some(debuff_windows),
            enemy_casts,
            interrupts,
            dispels,
            totals,
            boss_hp,
            timeline: Some(Timeline {
                step_ms: TIMELINE_STEP_MS,
                damage_done: self
                    .timeline
                    .iter()
                    .map(|step| step[Series::DamageDone as usize])
                    .collect(),
                healing_done: self
                    .timeline
                    .iter()
                    .map(|step| step[Series::HealingDone as usize])
                    .collect(),
                damage_taken: self
                    .timeline
                    .iter()
                    .map(|step| step[Series::DamageTaken as usize])
                    .collect(),
            }),
            events_parsed: self.events_parsed,
            pug: self.pug.then_some(true),
        }
    }

    fn classify_units(&self) -> Vec<UnitKind> {
        // Onlookers don't count: four druids with more health than Bandalar watch his whole fight.
        let fought = |u: &UnitAccum| u.damage_done > 0 || u.damage_taken_total > 0;
        let max_hostile_hp = self
            .units
            .iter()
            .filter(|u| types::is_hostile(u.flags) && fought(u))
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
                // A charmed player carries a hostile pet's flags until it ends; the GUID never changes.
                if types::is_group(u.flags) && u.guid.starts_with("Player-") {
                    UnitKind::Player
                } else if group_owned && !types::is_player_type(u.flags) {
                    UnitKind::Pet
                } else if types::is_group(u.flags) {
                    if types::is_pet_or_guardian(u.flags) {
                        UnitKind::Pet
                    } else {
                        UnitKind::Player
                    }
                } else if types::is_hostile(u.flags) {
                    if u.max_hp == max_hostile_hp && max_hostile_hp > 0 && fought(u)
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

    /// `None` without the game's own list: a few tracked buffs alone would read as a missing flask.
    fn buffs_at_start(&self, unit: &UnitAccum) -> Option<Vec<u32>> {
        let mut buffs = unit.buffs.clone()?;
        buffs.extend(self.buffs_before.get(&unit.guid).into_iter().flatten());
        buffs.sort_unstable();
        buffs.dedup();
        buffs.truncate(BUFF_CAP);
        Some(buffs)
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
            surname: if kind == UnitKind::Player { player_surname(&u.name) } else { None },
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
            talents: if kind == UnitKind::Player { u.talents.clone() } else { None },
            gear: if kind == UnitKind::Player { u.gear.clone() } else { None },
            buffs: if kind == UnitKind::Player { self.buffs_at_start(u) } else { None },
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

#[cfg(test)]
mod damage_hits_tests {
    use super::*;
    use chrono::NaiveDate;
    use types::flags;

    const PLAYER_FLAGS: u32 = flags::MINE | flags::TYPE_PLAYER;

    fn ts(ms: i64) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(2026, 1, 1).unwrap().and_hms_opt(20, 0, 0).unwrap()
            + chrono::Duration::milliseconds(ms)
    }

    fn builder() -> PullBuilder {
        PullBuilder::new(
            "1.0.0".to_owned(),
            "log.txt".to_owned(),
            Some("Test Zone".to_owned()),
            ts(0),
            EncounterInfo {
                id: 1,
                name: "Boss".to_owned(),
                difficulty: 1,
                group_size: 1,
                instance_id: 1,
            },
        )
    }

    fn finish(b: PullBuilder) -> PullSummary {
        b.finish(&chrono::Local, true, 10_000, ts(10_000))
    }

    /// Incoming hit on an arbitrary unit/flags, from `src_guid` (`None` for an unknown source).
    #[allow(clippy::too_many_arguments)]
    fn hit_on(
        dst_guid: &str,
        dst_name: &str,
        dst_flags: u32,
        src_guid: Option<&str>,
        spell_id: u64,
        amount: i64,
        t_ms: i64,
    ) -> Event {
        Event {
            ts: ts(t_ms),
            kind: EventKind::Damage {
                base: Base {
                    src_guid: src_guid.map(str::to_owned),
                    src_name: src_guid.map(|_| "Attacker".to_owned()),
                    src_flags: if src_guid.is_some() { PLAYER_FLAGS } else { 0 },
                    src_raid_flags: 0,
                    dst_guid: Some(dst_guid.to_owned()),
                    dst_name: Some(dst_name.to_owned()),
                    dst_flags,
                    dst_raid_flags: 0,
                },
                spell: types::SpellInfo { id: spell_id, name: "Fireball".to_owned(), school: 1 },
                adv: None,
                amount,
                overkill: -1,
                mitigation: types::Mitigation::default(),
                raw: "SPELL_DAMAGE",
            },
        }
    }

    /// Incoming hit on group player `Player-1` from `src_guid` (`None` for an unknown source).
    fn hit(src_guid: Option<&str>, spell_id: u64, amount: i64, t_ms: i64) -> Event {
        hit_on("Player-1", "Victim", PLAYER_FLAGS, src_guid, spell_id, amount, t_ms)
    }

    #[test]
    fn timeline_splits_group_damage_from_damage_taken_by_the_second() {
        const BOSS_FLAGS: u32 = flags::HOSTILE | flags::TYPE_NPC;
        let mut b = builder();
        b.on_event(&hit_on("Creature-1", "Boss", BOSS_FLAGS, Some("Player-2"), 5, 100, 200));
        b.on_event(&hit_on("Creature-1", "Boss", BOSS_FLAGS, Some("Player-2"), 5, 50, 900));
        b.on_event(&hit(None, 5, 30, 2500)); // falling, lava: nobody's damage
        b.on_event(&hit(Some("Player-2"), 5, 999, 2600)); // friendly fire is neither
        b.on_event(&hit_on("Creature-1", "Boss", BOSS_FLAGS, Some("Player-2"), 5, 7, 99_999_999));
        let base = Base {
            src_guid: Some("Player-1".to_owned()),
            src_flags: PLAYER_FLAGS,
            dst_guid: Some("Player-2".to_owned()),
            dst_flags: PLAYER_FLAGS,
            ..Base::default()
        };
        let spell = types::SpellInfo { id: 9, name: "Heal".to_owned(), school: 2 };
        let kind = EventKind::Heal { base, spell, adv: None, amount: 40, overhealing: 60 };
        b.on_event(&Event { ts: ts(1000), kind });
        assert_eq!(
            finish(b).timeline,
            Some(Timeline {
                step_ms: 1000,
                damage_done: vec![150, 0, 0],
                healing_done: vec![0, 40, 0],
                damage_taken: vec![0, 0, 30],
            })
        );
    }

    #[test]
    fn a_charmed_player_is_still_a_player_and_friendly_fire_is_not_damage_done() {
        // As the game logs it: an outsider's hostile pet, controlled by an NPC.
        const CHARMED: u32 = flags::OUTSIDER | flags::HOSTILE | flags::TYPE_PET | 0x200;
        const BOSS_FLAGS: u32 = flags::HOSTILE | flags::TYPE_NPC;
        let mut b = builder();
        b.on_event(&hit_on("Creature-1", "Boss", BOSS_FLAGS, Some("Player-1"), 5, 100, 100));
        b.on_event(&hit_on("Player-1", "Ada-One-Normal-US", PLAYER_FLAGS, None, 5, 1, 200));
        b.on_event(&hit_on("Creature-1", "Boss", BOSS_FLAGS, Some("Player-2"), 5, 70, 300));
        b.on_event(&hit_on("Player-1", "Ada-One-Normal-US", CHARMED, Some("Player-2"), 5, 30, 400));
        let summary = finish(b);
        let ada = summary.units.iter().position(|u| u.guid == "Player-1").unwrap();
        assert_eq!(summary.units[ada].kind, UnitKind::Player);
        assert_eq!(summary.units[ada].name, "Ada");
        assert_eq!(summary.units[ada].surname.as_deref(), Some("One"));
        let done = |guid: &str| {
            summary.totals.iter().find(|t| summary.units[t.unit].guid == guid).unwrap().damage_done
        };
        assert_eq!((done("Player-1"), done("Player-2")), (100, 70));
    }

    #[test]
    fn paired_swings_credit_mitigation_to_the_victim_once() {
        let mut b = builder();
        let line = r#"1/1/2026 20:00:01.0000  SWING_DAMAGE,Creature-0-7102-33-86563-3859-0001FB7D8B,"Wolf",0x10a48,0x80000000,Player-1,"Victim",0x512,0x80000000,Creature-0-7102-33-86563-3859-0001FB7D8B,0000000000000000,2538,2538,101,0,1002,0,0,0,1,0,0,0,-131.62,2179.69,0,2.8049,24,36,72,-1,1,3,11,17,nil,nil,nil"#;
        for raw in ["SWING_DAMAGE", "SWING_DAMAGE_LANDED"] {
            let crate::combatlog::parser::LineResult::Event(e) =
                crate::combatlog::parser::parse_line(&line.replace("SWING_DAMAGE", raw))
            else {
                panic!("invalid swing")
            };
            b.on_event(&e);
        }
        let summary = finish(b);
        let row = &summary.totals[0];
        assert_eq!(summary.units[row.unit].guid, "Player-1");
        assert_eq!(row.damage_taken, 36);
        assert_eq!(
            row.mitigation,
            Some(types::Mitigation { resisted: 3, blocked: 11, absorbed: 17, melee_hits: 1 })
        );
    }

    #[test]
    fn orders_hits_chronologically_and_nulls_unknown_source() {
        let mut b = builder();
        // Fed out of time order, and with a negative (non-damage) amount that must be dropped.
        b.on_event(&hit(Some("Player-2"), 100, 500, 2000));
        b.on_event(&hit(None, 2, 300, 1000));
        b.on_event(&hit(Some("Player-2"), 100, -50, 3000));
        let summary = finish(b);
        let dh = summary.damage_hits.expect("populated for a fresh capture");
        assert_eq!(dh.total, 2, "negative amounts aren't hits");
        assert_eq!(dh.hits.len(), 2);
        assert_eq!(dh.hits[0].t, 1000);
        assert_eq!(dh.hits[0].source, None, "no src_guid on the log line");
        assert_eq!(dh.hits[0].amount, 300);
        assert_eq!(dh.hits[1].t, 2000);
        assert_eq!(dh.hits[1].amount, 500);
        assert!(dh.hits[1].source.is_some());
    }

    #[test]
    fn remaps_unit_and_source_to_the_survivor_timeline_unit_indices() {
        let mut b = builder();
        b.on_event(&hit(Some("Player-2"), 100, 500, 1000));
        let summary = finish(b);
        let dh = summary.damage_hits.unwrap();
        let row = &dh.hits[0];
        assert_eq!(summary.units[row.unit].name, "Victim");
        assert_eq!(summary.units[row.source.unwrap()].name, "Attacker");
    }

    #[test]
    fn zero_hits_still_populates_the_object_for_a_fresh_capture() {
        let summary = finish(builder());
        let dh = summary.damage_hits.expect("None only means pre-feature history");
        assert_eq!(dh.total, 0);
        assert!(dh.hits.is_empty());
    }

    #[test]
    fn retains_only_the_hardest_hits_up_to_the_cap_once_truncating() {
        let total_fed = DAMAGE_HIT_CAP + 100;
        let mut b = builder();
        for i in 1..=total_fed {
            // Amount rises with insertion order; log time runs the other way, so the retained hardest
            // hits are both truncated correctly and still reported oldest-first.
            b.on_event(&hit(None, 1, i as i64, (total_fed - i) as i64));
        }
        let summary = finish(b);
        let dh = summary.damage_hits.unwrap();
        assert_eq!(
            dh.total, total_fed as u64,
            "total counts every hit seen, not just retained ones"
        );
        assert_eq!(dh.hits.len(), DAMAGE_HIT_CAP);
        let expected_min_amount = (total_fed - DAMAGE_HIT_CAP + 1) as i64;
        assert_eq!(dh.hits.iter().map(|h| h.amount).min().unwrap(), expected_min_amount);
        assert_eq!(dh.hits.iter().map(|h| h.amount).max().unwrap(), total_fed as i64);
        assert!(dh.hits.windows(2).all(|w| w[0].t <= w[1].t), "hits must stay chronological");
    }

    /// A pull queued before this field existed deserializes with `damage_hits: None`, not an error.
    #[test]
    fn legacy_json_without_the_field_deserializes_to_none() {
        let summary: PullSummary = serde_json::from_value(serde_json::json!({
            "v": 1,
            "source": {"companion_version": "0.9.0", "log_file": "x.txt", "build": "1.60.1",
                        "logger": {"guid": "Player-1", "name": "Coffee"}},
            "encounter": {"id": 1, "name": "Boss", "difficulty": 1, "group_size": 5, "instance_id": 33,
                          "zone": "Keep", "success": true, "fight_ms": 1000},
            "started_at": "2026-12-11T00:00:00Z",
            "ended_at": "2026-12-11T00:00:01Z",
            "boss_hp_pct_end": 0.0,
            "units": [],
            "tracks": {"step_ms": 500, "units": {}},
            "deaths": [],
            "damage_taken": [],
            "debuffs": [],
            "enemy_casts": [],
            "interrupts": [],
            "dispels": [],
            "totals": [],
            "boss_hp": [],
            "events_parsed": 0
        }))
        .unwrap();
        assert!(summary.damage_hits.is_none());
    }

    #[test]
    fn pets_and_totems_are_excluded_even_though_recap_still_covers_them() {
        const PET_FLAGS: u32 = flags::MINE | flags::TYPE_PET;
        const TOTEM_FLAGS: u32 = flags::MINE | flags::TYPE_GUARDIAN;
        let mut b = builder();
        b.on_event(&hit_on(
            "Creature-0-1",
            "Felhunter",
            PET_FLAGS,
            Some("Player-2"),
            200,
            400,
            1000,
        ));
        b.on_event(&hit_on(
            "Creature-0-2",
            "Earthbind Totem",
            TOTEM_FLAGS,
            Some("Player-2"),
            201,
            400,
            1500,
        ));
        // A real player hit in the same pull, to confirm the classifier isn't rejecting everything.
        b.on_event(&hit(Some("Player-2"), 202, 400, 2000));
        let summary = finish(b);
        let dh = summary.damage_hits.unwrap();
        assert_eq!(dh.total, 1, "pet/totem hits must not count toward damage_hits at all");
        assert_eq!(dh.hits.len(), 1);
        assert_eq!(dh.hits[0].spell_id, 202);
        assert_eq!(summary.units[dh.hits[0].unit].name, "Victim");
    }

    #[test]
    fn same_millisecond_hits_keep_their_arrival_order() {
        let mut b = builder();
        b.on_event(&hit(Some("Player-2"), 501, 100, 5000));
        b.on_event(&hit(Some("Player-2"), 502, 200, 5000));
        let summary = finish(b);
        let dh = summary.damage_hits.unwrap();
        assert_eq!(dh.hits.len(), 2);
        assert_eq!(
            dh.hits[0].spell_id, 501,
            "ties on t must stay in arrival order, not heap order"
        );
        assert_eq!(dh.hits[1].spell_id, 502);
    }
}

#[cfg(test)]
mod debuff_window_tests {
    use super::*;
    use chrono::NaiveDate;
    use types::flags;

    const BOSS_FLAGS: u32 = flags::HOSTILE | flags::TYPE_NPC;
    const PLAYER_FLAGS: u32 = flags::MINE | flags::TYPE_PLAYER;
    const DEBUFF_SPELL: u64 = 12345;
    const DEBUFF_NAME: &str = "Curse";

    fn ts(ms: i64) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(2026, 1, 1).unwrap().and_hms_opt(20, 0, 0).unwrap()
            + chrono::Duration::milliseconds(ms)
    }

    fn builder() -> PullBuilder {
        PullBuilder::new(
            "1.0.0".to_owned(),
            "log.txt".to_owned(),
            Some("Test Zone".to_owned()),
            ts(0),
            EncounterInfo {
                id: 1,
                name: "Boss".to_owned(),
                difficulty: 1,
                group_size: 1,
                instance_id: 1,
            },
        )
    }

    fn finish(b: PullBuilder, fight_ms: u64) -> PullSummary {
        b.finish(&chrono::Local, true, fight_ms, ts(fight_ms as i64))
    }

    fn boss_base(dst_guid: &str, dst_name: &str) -> Base {
        Base {
            src_guid: Some("Creature-0-1".to_owned()),
            src_name: Some("Boss".to_owned()),
            src_flags: BOSS_FLAGS,
            src_raid_flags: 0,
            dst_guid: Some(dst_guid.to_owned()),
            dst_name: Some(dst_name.to_owned()),
            dst_flags: PLAYER_FLAGS,
            dst_raid_flags: 0,
        }
    }

    fn spell(id: u64, name: &str) -> types::SpellInfo {
        types::SpellInfo { id, name: name.to_owned(), school: 1 }
    }

    fn apply(dst_guid: &str, dst_name: &str, spell_id: u64, t_ms: i64) -> Event {
        Event {
            ts: ts(t_ms),
            kind: EventKind::AuraApplied {
                base: boss_base(dst_guid, dst_name),
                spell: spell(spell_id, DEBUFF_NAME),
                aura_type: "DEBUFF".to_owned(),
                dose: false,
            },
        }
    }

    fn apply_dose(dst_guid: &str, dst_name: &str, spell_id: u64, t_ms: i64) -> Event {
        Event {
            ts: ts(t_ms),
            kind: EventKind::AuraApplied {
                base: boss_base(dst_guid, dst_name),
                spell: spell(spell_id, DEBUFF_NAME),
                aura_type: "DEBUFF".to_owned(),
                dose: true,
            },
        }
    }

    fn refresh(dst_guid: &str, dst_name: &str, spell_id: u64, t_ms: i64) -> Event {
        Event {
            ts: ts(t_ms),
            kind: EventKind::AuraRefresh {
                base: boss_base(dst_guid, dst_name),
                spell: spell(spell_id, DEBUFF_NAME),
                aura_type: "DEBUFF".to_owned(),
            },
        }
    }

    fn remove(dst_guid: &str, dst_name: &str, spell_id: u64, t_ms: i64) -> Event {
        Event {
            ts: ts(t_ms),
            kind: EventKind::AuraRemoved {
                base: boss_base(dst_guid, dst_name),
                spell: spell(spell_id, DEBUFF_NAME),
                aura_type: "DEBUFF".to_owned(),
                dose: false,
            },
        }
    }

    fn remove_dose(dst_guid: &str, dst_name: &str, spell_id: u64, t_ms: i64) -> Event {
        Event {
            ts: ts(t_ms),
            kind: EventKind::AuraRemoved {
                base: boss_base(dst_guid, dst_name),
                spell: spell(spell_id, DEBUFF_NAME),
                aura_type: "DEBUFF".to_owned(),
                dose: true,
            },
        }
    }

    fn dispel(dst_guid: &str, dst_name: &str, spell_id: u64, t_ms: i64) -> Event {
        Event {
            ts: ts(t_ms),
            kind: EventKind::Dispel {
                base: Base {
                    src_guid: Some("Player-2".to_owned()),
                    src_name: Some("Dispeller".to_owned()),
                    src_flags: PLAYER_FLAGS,
                    src_raid_flags: 0,
                    dst_guid: Some(dst_guid.to_owned()),
                    dst_name: Some(dst_name.to_owned()),
                    dst_flags: PLAYER_FLAGS,
                    dst_raid_flags: 0,
                },
                spell: spell(999, "Dispel Magic"),
                extra_spell_id: spell_id,
                extra_spell_name: DEBUFF_NAME.to_owned(),
            },
        }
    }

    fn unit_died(dst_guid: &str, dst_name: &str, t_ms: i64) -> Event {
        Event {
            ts: ts(t_ms),
            kind: EventKind::UnitDied {
                base: Base {
                    src_guid: None,
                    src_name: None,
                    src_flags: 0,
                    src_raid_flags: 0,
                    dst_guid: Some(dst_guid.to_owned()),
                    dst_name: Some(dst_name.to_owned()),
                    dst_flags: PLAYER_FLAGS,
                    dst_raid_flags: 0,
                },
            },
        }
    }

    #[test]
    fn apply_then_remove_produces_one_closed_window() {
        let mut b = builder();
        b.on_event(&apply("Player-1", "Victim", DEBUFF_SPELL, 1000));
        b.on_event(&remove("Player-1", "Victim", DEBUFF_SPELL, 5000));
        let summary = finish(b, 10_000);
        let windows = summary.debuff_windows.expect("populated for a fresh capture");
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].spell_id, DEBUFF_SPELL);
        assert_eq!(windows[0].t, 1000);
        assert_eq!(windows[0].end, Some(5000));
        assert_eq!(summary.debuffs.len(), 1);
        assert_eq!(summary.debuffs[0].count, 1);
        assert_eq!(summary.debuffs[0].uptime_ms, 4000);
    }

    #[test]
    fn dose_and_refresh_never_split_or_reopen_the_window() {
        let mut b = builder();
        b.on_event(&apply("Player-1", "Victim", DEBUFF_SPELL, 1000));
        b.on_event(&apply_dose("Player-1", "Victim", DEBUFF_SPELL, 2000));
        b.on_event(&refresh("Player-1", "Victim", DEBUFF_SPELL, 3000));
        b.on_event(&remove_dose("Player-1", "Victim", DEBUFF_SPELL, 4000));
        b.on_event(&remove("Player-1", "Victim", DEBUFF_SPELL, 5000));
        let summary = finish(b, 10_000);
        let windows = summary.debuff_windows.unwrap();
        assert_eq!(windows.len(), 1, "dose/refresh/dose-removal must not open extra windows");
        assert_eq!(windows[0].t, 1000);
        assert_eq!(windows[0].end, Some(5000), "only the real REMOVED closes the window");
        assert_eq!(summary.debuffs[0].count, 1, "dose changes must not count as reapplications");
        assert_eq!(summary.debuffs[0].uptime_ms, 4000);
    }

    #[test]
    fn repeated_applications_produce_separate_windows_and_accumulate_the_aggregate() {
        let mut b = builder();
        b.on_event(&apply("Player-1", "Victim", DEBUFF_SPELL, 1000));
        b.on_event(&remove("Player-1", "Victim", DEBUFF_SPELL, 2000));
        b.on_event(&apply("Player-1", "Victim", DEBUFF_SPELL, 3000));
        b.on_event(&remove("Player-1", "Victim", DEBUFF_SPELL, 4000));
        let summary = finish(b, 10_000);
        let windows = summary.debuff_windows.unwrap();
        assert_eq!(windows.len(), 2);
        assert_eq!((windows[0].t, windows[0].end), (1000, Some(2000)));
        assert_eq!((windows[1].t, windows[1].end), (3000, Some(4000)));
        assert_eq!(
            summary.debuffs[0].count, 2,
            "both applications must be counted, not overwritten"
        );
        assert_eq!(summary.debuffs[0].uptime_ms, 2000, "both windows' uptime must accumulate");
    }

    #[test]
    fn dispel_closes_the_window_without_a_matching_removed() {
        let mut b = builder();
        b.on_event(&apply("Player-1", "Victim", DEBUFF_SPELL, 1000));
        b.on_event(&dispel("Player-1", "Victim", DEBUFF_SPELL, 3000));
        let summary = finish(b, 10_000);
        let windows = summary.debuff_windows.unwrap();
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].end, Some(3000), "the dispel itself must close the open window");
        assert_eq!(summary.debuffs[0].uptime_ms, 2000);
        assert_eq!(summary.dispels.len(), 1, "the dispel is still reported normally");
    }

    #[test]
    fn unit_death_closes_every_open_window_on_that_unit() {
        let mut b = builder();
        b.on_event(&apply("Player-1", "Victim", DEBUFF_SPELL, 1000));
        b.on_event(&apply("Player-1", "Victim", 999, 1500)); // a second, distinct debuff
        b.on_event(&unit_died("Player-1", "Victim", 4000));
        let summary = finish(b, 10_000);
        let windows = summary.debuff_windows.unwrap();
        assert_eq!(windows.len(), 2);
        assert!(windows.iter().all(|w| w.end == Some(4000)), "death must close every open debuff");
    }

    #[test]
    fn still_open_at_segment_close_has_a_null_end_but_counts_toward_uptime() {
        let mut b = builder();
        b.on_event(&apply("Player-1", "Victim", DEBUFF_SPELL, 1000));
        let summary = finish(b, 6000);
        let windows = summary.debuff_windows.unwrap();
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].end, None, "still active at segment close: an open interval");
        assert_eq!(
            summary.debuffs[0].uptime_ms, 5000,
            "the aggregate must still credit uptime through fight end"
        );
    }

    #[test]
    fn removed_with_no_matching_open_window_is_a_no_op() {
        // The segment can start mid-debuff (applied before ENCOUNTER_START, never seen); its REMOVED must
        // not create a window or an aggregate row out of nothing.
        let mut b = builder();
        b.on_event(&remove("Player-1", "Victim", DEBUFF_SPELL, 2000));
        let summary = finish(b, 10_000);
        assert!(summary.debuff_windows.unwrap().is_empty());
        assert!(summary.debuffs.is_empty());
    }

    #[test]
    fn remaps_unit_indices_to_the_survivor_timeline() {
        let mut b = builder();
        b.on_event(&apply("Player-2", "Victim", DEBUFF_SPELL, 1000));
        b.on_event(&remove("Player-2", "Victim", DEBUFF_SPELL, 2000));
        let summary = finish(b, 10_000);
        let windows = summary.debuff_windows.unwrap();
        assert_eq!(summary.units[windows[0].unit].name, "Victim");
    }

    #[test]
    fn cap_truncates_the_window_list_but_never_the_aggregate() {
        let total_applications = DEBUFF_WINDOW_CAP + 50;
        let mut b = builder();
        for i in 0..total_applications {
            let t = (i * 10) as i64;
            b.on_event(&apply("Player-1", "Victim", DEBUFF_SPELL, t));
            b.on_event(&remove("Player-1", "Victim", DEBUFF_SPELL, t + 5));
        }
        let summary = finish(b, (total_applications * 10 + 100) as u64);
        let windows = summary.debuff_windows.unwrap();
        assert_eq!(windows.len(), DEBUFF_WINDOW_CAP, "the window list truncates at the cap");
        assert_eq!(
            summary.debuffs[0].count, total_applications as u32,
            "the aggregate must count every application regardless of the window cap"
        );
        assert_eq!(summary.debuffs[0].uptime_ms, (total_applications * 5) as u64);
    }

    /// A pull queued before this field existed deserializes with `debuff_windows: None`, not an error.
    #[test]
    fn legacy_json_without_the_field_deserializes_to_none() {
        let summary: PullSummary = serde_json::from_value(serde_json::json!({
            "v": 1,
            "source": {"companion_version": "0.9.0", "log_file": "x.txt", "build": "1.60.1",
                        "logger": {"guid": "Player-1", "name": "Coffee"}},
            "encounter": {"id": 1, "name": "Boss", "difficulty": 1, "group_size": 5, "instance_id": 33,
                          "zone": "Keep", "success": true, "fight_ms": 1000},
            "started_at": "2026-12-11T00:00:00Z",
            "ended_at": "2026-12-11T00:00:01Z",
            "boss_hp_pct_end": 0.0,
            "units": [],
            "tracks": {"step_ms": 500, "units": {}},
            "deaths": [],
            "damage_taken": [],
            "debuffs": [],
            "enemy_casts": [],
            "interrupts": [],
            "dispels": [],
            "totals": [],
            "boss_hp": [],
            "events_parsed": 0
        }))
        .unwrap();
        assert!(summary.debuff_windows.is_none());
    }
}

#[cfg(test)]
mod player_cast_tests {
    use super::*;
    use chrono::NaiveDate;
    use types::flags;

    const PLAYER_FLAGS: u32 = flags::MINE | flags::TYPE_PLAYER;
    const PET_FLAGS: u32 = flags::MINE | flags::TYPE_PET;

    fn ts(ms: i64) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(2026, 1, 1).unwrap().and_hms_opt(20, 0, 0).unwrap()
            + chrono::Duration::milliseconds(ms)
    }

    fn builder() -> PullBuilder {
        PullBuilder::new(
            "1.0.0".to_owned(),
            "log.txt".to_owned(),
            Some("Test Zone".to_owned()),
            ts(0),
            EncounterInfo {
                id: 1,
                name: "Boss".to_owned(),
                difficulty: 1,
                group_size: 1,
                instance_id: 1,
            },
        )
    }

    fn finish(b: PullBuilder) -> PullSummary {
        b.finish(&chrono::Local, true, 10_000, ts(10_000))
    }

    fn cast_success(
        src_guid: &str,
        src_name: &str,
        src_flags: u32,
        spell_id: u64,
        spell_name: &str,
        t_ms: i64,
    ) -> Event {
        Event {
            ts: ts(t_ms),
            kind: EventKind::CastSuccess {
                base: Base {
                    src_guid: Some(src_guid.to_owned()),
                    src_name: Some(src_name.to_owned()),
                    src_flags,
                    src_raid_flags: 0,
                    dst_guid: Some("Creature-0-1-1-1-1-00000001".to_owned()),
                    dst_name: Some("Boss".to_owned()),
                    dst_flags: flags::HOSTILE,
                    dst_raid_flags: 0,
                },
                spell: types::SpellInfo { id: spell_id, name: spell_name.to_owned(), school: 1 },
                adv: None,
            },
        }
    }

    #[test]
    fn captures_successful_player_casts_in_order_with_remapped_unit_indices() {
        let mut b = builder();
        b.on_event(&cast_success("Player-1", "P1", PLAYER_FLAGS, 100, "Fireball", 1000));
        b.on_event(&cast_success("Player-1", "P1", PLAYER_FLAGS, 101, "Frostbolt", 2000));
        let summary = finish(b);
        let casts = summary.player_casts.expect("populated for a fresh capture");
        assert!(!summary.player_casts_truncated);
        assert_eq!(casts.len(), 2);
        assert_eq!(casts[0].t, 1000);
        assert_eq!(casts[0].spell_id, 100);
        assert_eq!(casts[0].spell, "Fireball");
        assert_eq!(summary.units[casts[0].unit].name, "P1");
        assert_eq!(casts[1].t, 2000);
        assert_eq!(casts[1].spell_id, 101);
    }

    #[test]
    fn delayed_casts_are_sorted_without_reordering_simultaneous_spells() {
        let mut b = builder();
        for (id, t) in [(23, 2500), (13, 2500), (33, 1000)] {
            b.on_event(&cast_success("Player-1", "P1", PLAYER_FLAGS, id, "Spell", t));
        }
        let casts = finish(b).player_casts.unwrap();
        assert_eq!(casts.iter().map(|c| c.spell_id).collect::<Vec<_>>(), [33, 23, 13]);
    }

    #[test]
    fn excludes_pet_and_npc_casts() {
        let mut b = builder();
        b.on_event(&cast_success(
            "Creature-0-1-1-1-2-00000002",
            "Pet",
            PET_FLAGS,
            200,
            "Bite",
            500,
        ));
        let summary = finish(b);
        assert!(
            summary.player_casts.unwrap().is_empty(),
            "player_casts is players only, pets/NPCs are excluded"
        );
    }

    #[test]
    fn excludes_casts_with_spell_id_zero() {
        let mut b = builder();
        b.on_event(&cast_success("Player-1", "P1", PLAYER_FLAGS, 0, "Garbage", 500));
        let summary = finish(b);
        assert!(summary.player_casts.unwrap().is_empty(), "contract requires spell_id > 0");
    }

    #[test]
    fn zero_casts_still_populates_the_field_for_a_fresh_capture() {
        let summary = finish(builder());
        let casts = summary.player_casts.expect("None only means pre-feature history");
        assert!(casts.is_empty());
        assert!(!summary.player_casts_truncated);
    }

    #[test]
    fn caps_at_player_cast_cap_and_flags_truncation() {
        let total_fed = PLAYER_CAST_CAP + 50;
        let mut b = builder();
        for i in 0..total_fed {
            b.on_event(&cast_success("Player-1", "P1", PLAYER_FLAGS, 1, "Spell", i as i64));
        }
        let summary = finish(b);
        let casts = summary.player_casts.unwrap();
        assert_eq!(casts.len(), PLAYER_CAST_CAP);
        assert!(summary.player_casts_truncated);
    }

    /// A pull queued before this field existed deserializes with `player_casts: None`, not an error.
    #[test]
    fn legacy_json_without_the_field_deserializes_to_none() {
        let summary: PullSummary = serde_json::from_value(serde_json::json!({
            "v": 1,
            "source": {"companion_version": "0.9.0", "log_file": "x.txt", "build": "1.60.1",
                        "logger": {"guid": "Player-1", "name": "Coffee"}},
            "encounter": {"id": 1, "name": "Boss", "difficulty": 1, "group_size": 5, "instance_id": 33,
                          "zone": "Keep", "success": true, "fight_ms": 1000},
            "started_at": "2026-12-11T00:00:00Z",
            "ended_at": "2026-12-11T00:00:01Z",
            "boss_hp_pct_end": 0.0,
            "units": [],
            "tracks": {"step_ms": 500, "units": {}},
            "deaths": [],
            "damage_taken": [],
            "debuffs": [],
            "enemy_casts": [],
            "interrupts": [],
            "dispels": [],
            "totals": [],
            "boss_hp": [],
            "events_parsed": 0
        }))
        .unwrap();
        assert!(summary.player_casts.is_none());
        assert!(!summary.player_casts_truncated, "missing field defaults to false");
    }

    /// Old queued JSON with a player unit missing the new `talents`/`gear` fields still deserializes.
    #[test]
    fn legacy_unit_json_without_talents_or_gear_deserializes_to_none() {
        let unit: Unit = serde_json::from_value(serde_json::json!({
            "guid": "Player-1",
            "name": "Coffee",
            "kind": "player"
        }))
        .unwrap();
        assert!(unit.talents.is_none());
        assert!(unit.gear.is_none());
        assert!(unit.buffs.is_none());
    }
}
