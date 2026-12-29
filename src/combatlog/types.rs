//! Shared types: the parser's `Event`/`Base`/`Advanced`/`SpellInfo`, and the PullSummary v1 payload
//! (`companion/../..` contract: `local://pull-review-contract.md`), serialized exactly per the shared contract.

use chrono::{DateTime, NaiveDateTime, Utc};
use serde::{Deserialize, Serialize};

/// Unit flag bits (base 8 fields' `srcFlags`/`dstFlags`). See `docs/combat-log-format.md` (sylvanai, MIT) and
/// the contract.
pub mod flags {
    pub const MINE: u32 = 0x1;
    pub const PARTY: u32 = 0x2;
    pub const RAID: u32 = 0x4;
    pub const OUTSIDER: u32 = 0x8;
    pub const FRIENDLY: u32 = 0x10;
    pub const NEUTRAL: u32 = 0x20;
    pub const HOSTILE: u32 = 0x40;
    pub const TYPE_PLAYER: u32 = 0x400;
    pub const TYPE_NPC: u32 = 0x800;
    pub const TYPE_PET: u32 = 0x1000;
    pub const TYPE_GUARDIAN: u32 = 0x2000;
    /// Group membership (affiliation bits): never "any player" -- strangers nearby must not pollute stats.
    pub const GROUP: u32 = MINE | PARTY | RAID;
}

pub fn is_group(unit_flags: u32) -> bool {
    unit_flags & flags::GROUP != 0
}

pub fn is_hostile(unit_flags: u32) -> bool {
    unit_flags & flags::HOSTILE != 0
}

pub fn is_pet_or_guardian(unit_flags: u32) -> bool {
    unit_flags & (flags::TYPE_PET | flags::TYPE_GUARDIAN) != 0
}

pub fn is_player_type(unit_flags: u32) -> bool {
    unit_flags & flags::TYPE_PLAYER != 0
}

/// The 8 base fields every `CLEU` (combat log event unfiltered) line carries.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Base {
    pub src_guid: Option<String>,
    pub src_name: Option<String>,
    pub src_flags: u32,
    pub src_raid_flags: u32,
    pub dst_guid: Option<String>,
    pub dst_name: Option<String>,
    pub dst_flags: u32,
    pub dst_raid_flags: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpellInfo {
    pub id: u64,
    pub name: String,
    pub school: u32,
}

/// The 19-field "advanced combat logging" block. `info_guid`'s HP/position are described: the source for most
/// events, the target for `SWING_DAMAGE_LANDED`.
#[derive(Debug, Clone, PartialEq)]
pub struct Advanced {
    pub info_guid: Option<String>,
    pub owner_guid: Option<String>,
    pub cur_hp: i64,
    pub max_hp: i64,
    pub pos_x: f64,
    pub pos_y: f64,
    /// The zone/floor id the position above is in (combat log's `uiMapID`; 0 if unparsed).
    pub ui_map_id: u32,
    pub facing: f64,
    /// Unit level for NPCs, item level for players (see `docs/combat-log-format.md`).
    pub level: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Event {
    /// Local wall-clock timestamp, as written in the log (no timezone).
    pub ts: NaiveDateTime,
    pub kind: EventKind,
}

#[derive(Debug, Clone, PartialEq)]
pub enum EventKind {
    Header {
        version: u32,
        build: Option<String>,
        /// `ADVANCED_LOG_ENABLED` from the header: `false` means position/HP data is missing this session.
        advanced: Option<bool>,
    },
    ZoneChange {
        instance_id: Option<i64>,
        zone_name: Option<String>,
        difficulty_id: Option<i64>,
    },
    EncounterStart {
        encounter_id: u64,
        name: String,
        difficulty: u32,
        group_size: u32,
        instance_id: u64,
    },
    EncounterEnd {
        encounter_id: u64,
        name: String,
        difficulty: u32,
        group_size: u32,
        success: bool,
        fight_time_ms: u64,
    },
    CombatantInfo {
        guid: String,
        spec: Option<u32>,
        ilvl: Option<f64>,
        /// `(nodeId, entryId, rank)` triples from the talent list, capped and validated per the contract
        /// (`nodeId >= 1`, `rank` 1..=5, unique `nodeId`); empty on an older log shape with no talent list.
        talents: Vec<TalentRow>,
        /// `(slot, itemId, enchantId)` triples for nonzero gear slots (`slot` 1..=19, the WoW inventory
        /// slot); empty on an older log shape with no gear list.
        gear: Vec<GearRow>,
        /// Spell ids of the buffs up as the fight started. `None` on an older log shape with no buff list.
        buffs: Option<Vec<u32>>,
    },
    UnitDied {
        base: Base,
    },
    Summon {
        base: Base,
    },
    /// `SWING_DAMAGE`/`SWING_DAMAGE_LANDED`/`SPELL_DAMAGE`/`SPELL_PERIODIC_DAMAGE`/`RANGE_DAMAGE`/
    /// `DAMAGE_SHIELD`/`ENVIRONMENTAL_DAMAGE`, already resolved to a synthetic "Melee" (id 1) or
    /// environmental (id 0) spell where the raw event has none.
    Damage {
        base: Base,
        spell: SpellInfo,
        adv: Option<Advanced>,
        amount: i64,
        overkill: i64,
        mitigation: Mitigation,
        /// The raw event name, used to pair `SWING_DAMAGE`/`SWING_DAMAGE_LANDED` twins.
        raw: &'static str,
    },
    Heal {
        base: Base,
        spell: SpellInfo,
        adv: Option<Advanced>,
        amount: i64,
        overhealing: i64,
    },
    CastStart {
        base: Base,
        spell: SpellInfo,
    },
    CastSuccess {
        base: Base,
        spell: SpellInfo,
        adv: Option<Advanced>,
    },
    Interrupt {
        base: Base,
        spell: SpellInfo,
        extra_spell_id: u64,
        extra_spell_name: String,
    },
    Dispel {
        base: Base,
        spell: SpellInfo,
        extra_spell_id: u64,
        extra_spell_name: String,
    },
    AuraApplied {
        base: Base,
        spell: SpellInfo,
        aura_type: String,
        /// `true` for `SPELL_AURA_APPLIED_DOSE` (a stack added to an already-active aura): the aura was
        /// already up, so this must never start a new debuff window or bump the reapplication count.
        dose: bool,
    },
    /// `SPELL_AURA_REFRESH`: the aura's duration was renewed while it was already active. Never starts a
    /// new window by itself; only a defensive fallback opens one if none is already open for the unit.
    AuraRefresh {
        base: Base,
        spell: SpellInfo,
        aura_type: String,
    },
    AuraRemoved {
        base: Base,
        spell: SpellInfo,
        aura_type: String,
        /// `true` for `SPELL_AURA_REMOVED_DOSE` (a stack removed but the aura is still up): must never
        /// close the debuff window. `false` covers `SPELL_AURA_REMOVED`, `_BROKEN` and `_BROKEN_SPELL`,
        /// every case where the aura is actually gone.
        dose: bool,
    },
    /// Recognized but not relevant to PullSummary (e.g. `SPELL_CAST_FAILED`, `SPELL_ENERGIZE`, misses).
    Ignored,
}

// ---------------------------------------------------------------------------------------------
// PullSummary v1 (Companion -> API). Field names and shape mirror `local://pull-review-contract.md` exactly.

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PullSummary {
    pub v: u32,
    pub source: Source,
    pub encounter: Encounter,
    pub started_at: DateTime<Utc>,
    pub ended_at: DateTime<Utc>,
    pub boss_hp_pct_end: Option<f64>,
    pub units: Vec<Unit>,
    pub tracks: Tracks,
    pub deaths: Vec<Death>,
    pub damage_taken: Vec<DamageTaken>,
    /// Ordered successful player spell casts, for per-player rotation review. `None`/absent on pulls
    /// recorded before this field existed; always populated (possibly with zero casts) on pulls recorded
    /// since, capped at [`crate::combatlog::summary::PullBuilder`]'s retention limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub player_casts: Option<Vec<PlayerCast>>,
    /// `true` if more successful player casts occurred than the retention cap kept in `player_casts`.
    #[serde(default)]
    pub player_casts_truncated: bool,
    /// Individual incoming player hits, for the survivor timeline. `None`/absent on pulls recorded before
    /// this field existed; always populated (possibly with zero hits) on pulls recorded since.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub damage_hits: Option<DamageHits>,
    pub debuffs: Vec<DebuffUptime>,
    /// Timed hostile-debuff windows on group members, application order. `None`/absent on pulls recorded
    /// before this field existed; always populated (possibly with zero windows) on pulls recorded since.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub debuff_windows: Option<Vec<DebuffWindow>>,
    pub enemy_casts: Vec<EnemyCast>,
    pub interrupts: Vec<Interrupt>,
    pub dispels: Vec<Dispel>,
    pub totals: Vec<UnitTotals>,
    pub boss_hp: Vec<(u64, f64)>,
    /// The whole group's damage, healing and damage taken in each step of the fight, for the report's graph.
    /// `None`/absent on pulls recorded before this field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeline: Option<Timeline>,
    pub events_parsed: u64,
    /// `true` only for an opt-in pickup-run upload (`--upload-log --pug`, or the PUG toggle before a live
    /// pull); omitted entirely (not `false`) for an ordinary guild pull, so a server that rejects unknown
    /// fields still accepts guild uploads unchanged. The server indexes a `pug` pull only to its uploader,
    /// with an unlisted/shareable review URL and no guild-facing posts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pug: Option<bool>,
}

/// `timeline`: three series of equal length, one entry per `step_ms` from `ENCOUNTER_START`. Damage done leaves
/// out hits on the group itself; damage taken counts only hits from outside it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Timeline {
    pub step_ms: u64,
    pub damage_done: Vec<u64>,
    pub healing_done: Vec<u64>,
    pub damage_taken: Vec<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Source {
    pub companion_version: String,
    pub log_file: String,
    pub build: String,
    pub logger: Logger,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Logger {
    pub guid: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Encounter {
    pub id: u64,
    pub name: String,
    pub difficulty: u32,
    pub group_size: u32,
    pub instance_id: u64,
    pub zone: String,
    pub success: bool,
    pub fight_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnitKind {
    Player,
    Pet,
    Boss,
    Npc,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Unit {
    pub guid: String,
    pub name: String,
    /// Player units only. The site needs it to link the player's character page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub surname: Option<String>,
    pub kind: UnitKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spec_id: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ilvl: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_hp: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub npc_id: Option<u64>,
    /// `(nodeId, entryId, rank)` triples from `COMBATANT_INFO`, player units only. `None`/absent on pulls
    /// recorded before this field existed, on non-player units, or when the log carried no talent list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub talents: Option<Vec<TalentRow>>,
    /// `(slot, itemId, enchantId)` triples from `COMBATANT_INFO`, player units only, nonzero items only.
    /// `None`/absent on pulls recorded before this field existed, on non-player units, or when the log
    /// carried no gear list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gear: Option<Vec<GearRow>>,
    /// Spell ids of the buffs up as the fight started, player units only, lowest first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub buffs: Option<Vec<u32>>,
}

/// One entry in `units[].talents`: `(nodeId, entryId, rank)` from `COMBATANT_INFO`'s talent list.
pub type TalentRow = (u32, u32, u8);

/// One entry in `units[].gear`: `(slot, itemId, enchantId)` from `COMBATANT_INFO`'s gear list. `slot` is the
/// WoW inventory slot (1-19); `enchantId` is 0 when the item carries no enchant.
pub type GearRow = (u8, u32, u32);

/// One entry in `player_casts`: a successful player spell cast, in cast order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlayerCast {
    pub t: u64,
    pub unit: usize,
    pub spell_id: u64,
    pub spell: String,
}

/// One track sample: `[t, posX, posY, hp_pct, uiMapID]` (ms from START, world yards, percent, the map/floor id).
pub type TrackRow = (u64, f64, f64, f64, u32);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Tracks {
    pub step_ms: u64,
    pub units: std::collections::BTreeMap<String, Vec<TrackRow>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Death {
    pub unit: usize,
    pub t: u64,
    pub x: f64,
    pub y: f64,
    pub killing_blow: KillingBlow,
    pub recap: Vec<RecapRow>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KillingBlow {
    pub source: usize,
    pub spell_id: u64,
    pub spell: String,
    pub amount: i64,
    pub overkill: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecapRow {
    pub t: u64,
    pub kind: String,
    pub source: usize,
    pub spell_id: u64,
    pub spell: String,
    pub amount: i64,
    pub hp_pct: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DamageTaken {
    pub unit: usize,
    pub spell_id: u64,
    pub spell: String,
    pub source_npc_id: Option<u64>,
    pub hits: u32,
    pub amount: i64,
}

/// The individual-hit companion to `damage_taken`'s per-spell aggregates: up to 4096 of the hardest positive
/// incoming hits recorded on group members during the pull, ordered chronologically.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DamageHits {
    /// Count of all qualifying hits seen before the retention cap truncated `hits`; can exceed `hits.len()`.
    pub total: u64,
    pub hits: Vec<DamageHit>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DamageHit {
    pub t: u64,
    pub unit: usize,
    /// `None` when the log didn't carry a source GUID for the hit (e.g. environmental damage).
    pub source: Option<usize>,
    pub spell_id: u64,
    pub spell: String,
    pub amount: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DebuffUptime {
    pub unit: usize,
    pub spell_id: u64,
    pub spell: String,
    pub count: u32,
    pub uptime_ms: u64,
}

/// One hostile debuff instance on a group member, application to removal, in application order: the pull
/// replay's timed-debuff track. `None`/absent on pulls recorded before this field existed; always populated
/// (possibly with zero windows) on pulls recorded since, capped at [`crate::combatlog::summary::PullBuilder`]'s
/// retention limit (dose changes and refreshes never split or extend this beyond the one window they
/// belong to; `debuffs`' aggregate counts and uptime stay complete even past the cap).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DebuffWindow {
    pub unit: usize,
    pub spell_id: u64,
    pub spell: String,
    pub t: u64,
    /// `None` if the debuff was still active when the segment closed (fight end, or an open pull abandoned
    /// by the watchdog).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EnemyCast {
    pub t: u64,
    pub source: usize,
    pub event: String,
    pub spell_id: u64,
    pub spell: String,
    pub target: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Interrupt {
    pub t: u64,
    pub source: usize,
    pub target: usize,
    pub spell_id: u64,
    pub spell: String,
    pub extra_spell_id: u64,
    pub extra_spell: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Dispel {
    pub t: u64,
    pub source: usize,
    pub target: usize,
    pub spell_id: u64,
    pub spell: String,
    pub extra_spell_id: u64,
    pub extra_spell: String,
}

/// Explicit amounts prevented on landed damage events. Does not include armor, misses or full absorbs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Mitigation {
    pub resisted: u64,
    pub blocked: u64,
    pub absorbed: u64,
    pub melee_hits: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UnitTotals {
    pub unit: usize,
    pub damage_done: i64,
    pub healing_done: i64,
    pub overhealing: i64,
    pub damage_taken: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mitigation: Option<Mitigation>,
}
