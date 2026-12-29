//! Line parser for the WoW: Forever V22 combat log format, ported from the facts and edge cases verified
//! against real logs in `/tmp/sylvanai/docs/combat-log-format.md` (MIT, github.com/Arwalk/sylvanai), not its
//! Python structure. Pure: no I/O. Bad lines never panic; [`parse_line`] returns [`LineResult::Bad`] and the
//! caller counts them.

use chrono::NaiveDateTime;

use super::types::{Advanced, Base, Event, EventKind, GearRow, Mitigation, SpellInfo, TalentRow};

/// One parsed line, or a note that it could not be read.
#[derive(Debug, Clone, PartialEq)]
// `Event` is matched by value everywhere (parser dispatch, segmenter, tests); boxing it would churn every
// call site for a one-time ~250 byte saving per parsed line, which isn't on a hot allocation path.
#[allow(clippy::large_enum_variant)]
pub enum LineResult {
    Event(Event),
    /// A recognized log line whose event type carries nothing the summarizer needs (e.g. `SPELL_CAST_FAILED`,
    /// `SWING_MISSED`). Not an error.
    Ignored,
    /// Could not be parsed as a combat log line at all (bad timestamp, truncated base fields, ...).
    Bad,
}

const MELEE_SPELL_ID: u64 = 1;
const MELEE_SPELL_NAME: &str = "Melee";

/// Parse one combat log line (without its trailing newline; CRLF or LF both fine).
pub fn parse_line(line: &str) -> LineResult {
    let line = line.trim_end_matches(['\r', '\n']);
    if line.trim().is_empty() {
        return LineResult::Ignored;
    }
    let Some((ts, payload)) = split_line(line) else {
        return LineResult::Bad;
    };
    if payload.is_empty() {
        return LineResult::Bad;
    }
    let mut tokens = tokenize(payload);
    if tokens.is_empty() {
        return LineResult::Bad;
    }
    let name = unquote(&tokens.remove(0)).to_owned();
    match name.as_str() {
        "COMBAT_LOG_VERSION" => parse_header(ts, &tokens),
        "ZONE_CHANGE" => parse_zone_change(ts, &tokens),
        "ENCOUNTER_START" => parse_encounter_start(ts, &tokens),
        "ENCOUNTER_END" => parse_encounter_end(ts, &tokens),
        "COMBATANT_INFO" => parse_combatant_info(ts, &tokens),
        "MAP_CHANGE" => LineResult::Ignored, // uiMapID, name, x0, x1, y0, y1: no base-8 unit fields
        _ => parse_cleu(ts, &name, &tokens),
    }
}

/// `"<date> <time>  payload"`, tolerant of any run of whitespace between the three parts.
///
/// Since December 2026 the client ends the time with the machine's UTC offset in hours
/// (`12/14/2026 20:14:49.171-6`). It's dropped: the log is written on the machine the companion runs on, and the
/// segmenter already reads every time in that machine's zone.
fn split_line(line: &str) -> Option<(NaiveDateTime, &str)> {
    let ws1 = line.find(char::is_whitespace)?;
    let date = &line[..ws1];
    let after = line[ws1..].trim_start();
    let ws2 = after.find(char::is_whitespace)?;
    let time = &after[..ws2];
    let time = time.find(['+', '-']).map_or(time, |sign| &time[..sign]);
    let payload = after[ws2..].trim_start();
    let ts =
        NaiveDateTime::parse_from_str(&format!("{date} {time}"), "%m/%d/%Y %H:%M:%S%.f").ok()?;
    Some((ts, payload))
}

/// Split on commas outside quotes and outside nested `()`/`[]` (only `COMBATANT_INFO` nests, but this is safe
/// for every line). Keeps surrounding quotes/brackets in the token; callers unquote/unwrap as needed.
fn tokenize(payload: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut depth: i32 = 0;
    let mut in_quotes = false;
    for c in payload.chars() {
        match c {
            '"' => {
                in_quotes = !in_quotes;
                cur.push(c);
            }
            '(' | '[' if !in_quotes => {
                depth += 1;
                cur.push(c);
            }
            ')' | ']' if !in_quotes => {
                depth -= 1;
                cur.push(c);
            }
            ',' if !in_quotes && depth <= 0 => {
                tokens.push(std::mem::take(&mut cur));
            }
            _ => cur.push(c),
        }
    }
    tokens.push(cur);
    tokens
}

fn unquote(tok: &str) -> &str {
    let t = tok.trim();
    t.strip_prefix('"').and_then(|s| s.strip_suffix('"')).unwrap_or(t)
}

fn str_field(tok: &str) -> Option<String> {
    let t = unquote(tok);
    if t.is_empty() || t == "nil" { None } else { Some(t.to_owned()) }
}

fn int_field(tok: &str) -> Option<i64> {
    let t = unquote(tok);
    if t.is_empty() || t == "nil" {
        return None;
    }
    t.parse::<i64>().ok().or_else(|| t.parse::<f64>().ok().map(|f| f.round() as i64))
}

fn float_field(tok: &str) -> Option<f64> {
    let t = unquote(tok);
    if t.is_empty() || t == "nil" { None } else { t.parse::<f64>().ok() }
}

const NIL_GUID: &str = "0000000000000000";

fn guid_field(tok: &str) -> Option<String> {
    let t = unquote(tok);
    if t.is_empty() || t == "nil" || t == NIL_GUID { None } else { Some(t.to_owned()) }
}

fn hex_flags(tok: &str) -> u32 {
    let t = unquote(tok);
    if let Some(hex) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        u32::from_str_radix(hex, 16).unwrap_or(0)
    } else {
        t.parse::<u32>().unwrap_or(0)
    }
}

/// The NPC id out of a `Creature-0-<server>-<instance>-<zone>-<npcId>-<spawn>` GUID (field index 5, 0-based).
/// Obfuscated spawn suffixes don't affect it.
pub fn npc_id_from_guid(guid: &str) -> Option<u64> {
    if !guid.starts_with("Creature-") && !guid.starts_with("Vehicle-") {
        return None;
    }
    guid.split('-').nth(5)?.parse::<u64>().ok()
}

/// The first name out of a player's `"Name-Surname-Normal-US"`-style display name: never assume a fixed
/// part count, just take the first `-`-delimited part.
pub fn player_short_name(name: &str) -> String {
    name.split('-').next().unwrap_or(name).to_owned()
}

/// The surname out of a Forever player's `"Name-Surname-Ruleset-Region"` display name. Any other shape has a
/// realm there or nothing at all, so it gives `None`.
pub fn player_surname(name: &str) -> Option<String> {
    match name.split('-').collect::<Vec<_>>()[..] {
        [_, surname, _, _] if !surname.is_empty() => Some(surname.to_owned()),
        _ => None,
    }
}

fn parse_header(ts: NaiveDateTime, tokens: &[String]) -> LineResult {
    let Some(version) = tokens.first().and_then(|t| int_field(t)) else {
        return LineResult::Bad;
    };
    let build = tokens
        .iter()
        .position(|t| unquote(t) == "BUILD_VERSION")
        .and_then(|i| tokens.get(i + 1))
        .and_then(|t| str_field(t));
    let advanced = tokens
        .iter()
        .position(|t| unquote(t) == "ADVANCED_LOG_ENABLED")
        .and_then(|i| tokens.get(i + 1))
        .and_then(|t| int_field(t))
        .map(|v| v != 0);
    LineResult::Event(Event {
        ts,
        kind: EventKind::Header { version: version as u32, build, advanced },
    })
}

fn parse_zone_change(ts: NaiveDateTime, tokens: &[String]) -> LineResult {
    if tokens.len() < 2 {
        return LineResult::Bad;
    }
    let instance_id = tokens.first().and_then(|t| int_field(t));
    let zone_name = tokens.get(1).and_then(|t| str_field(t));
    let difficulty_id = tokens.get(2).and_then(|t| int_field(t));
    LineResult::Event(Event {
        ts,
        kind: EventKind::ZoneChange { instance_id, zone_name, difficulty_id },
    })
}

fn parse_encounter_start(ts: NaiveDateTime, tokens: &[String]) -> LineResult {
    if tokens.len() < 5 {
        return LineResult::Bad;
    }
    let Some(encounter_id) = int_field(&tokens[0]) else { return LineResult::Bad };
    let name = str_field(&tokens[1]).unwrap_or_default();
    let difficulty = int_field(&tokens[2]).unwrap_or(0) as u32;
    let group_size = int_field(&tokens[3]).unwrap_or(0) as u32;
    let instance_id = int_field(&tokens[4]).unwrap_or(0) as u64;
    LineResult::Event(Event {
        ts,
        kind: EventKind::EncounterStart {
            encounter_id: encounter_id as u64,
            name,
            difficulty,
            group_size,
            instance_id,
        },
    })
}

fn parse_encounter_end(ts: NaiveDateTime, tokens: &[String]) -> LineResult {
    if tokens.len() < 6 {
        return LineResult::Bad;
    }
    let Some(encounter_id) = int_field(&tokens[0]) else { return LineResult::Bad };
    let name = str_field(&tokens[1]).unwrap_or_default();
    let difficulty = int_field(&tokens[2]).unwrap_or(0) as u32;
    let group_size = int_field(&tokens[3]).unwrap_or(0) as u32;
    let success = int_field(&tokens[4]).unwrap_or(0) != 0;
    let fight_time_ms = int_field(&tokens[5]).unwrap_or(0).max(0) as u64;
    LineResult::Event(Event {
        ts,
        kind: EventKind::EncounterEnd {
            encounter_id: encounter_id as u64,
            name,
            difficulty,
            group_size,
            success,
            fight_time_ms,
        },
    })
}

/// `GUID, faction, <stat numbers>, specId, [talents], (0,0,0,0), [gear], [auras], 1, 0, 0, 0`. The stat count
/// varies (retail has 21 named stats, Forever keeps a plain list per the doc), so instead of a fixed offset
/// this scans for the first nested `(`/`[` token (the talent list) and reads `specId` as the scalar right
/// before it, and the gear list as the second nested token after it.
fn parse_combatant_info(ts: NaiveDateTime, tokens: &[String]) -> LineResult {
    let Some(guid) = tokens.first().and_then(|t| guid_field(t)) else {
        return LineResult::Bad;
    };
    let Some(talents_idx) =
        tokens.iter().enumerate().skip(2).find(|(_, t)| starts_nested(t)).map(|(i, _)| i)
    else {
        return LineResult::Event(Event {
            ts,
            kind: EventKind::CombatantInfo {
                guid,
                spec: None,
                ilvl: None,
                talents: Vec::new(),
                gear: Vec::new(),
                buffs: None,
            },
        });
    };
    if talents_idx == 0 {
        return LineResult::Bad;
    }
    let spec = int_field(&tokens[talents_idx - 1]).map(|v| v as u32);
    let talents = parse_talents(&tokens[talents_idx]);
    let gear_idx = talents_idx + 2; // talents, (0,0,0,0), gear
    let (ilvl, gear) = tokens.get(gear_idx).map(|t| parse_gear(t)).unwrap_or((None, Vec::new()));
    let buffs = tokens.get(gear_idx + 1).filter(|t| starts_nested(t)).map(|t| parse_buffs(t));
    LineResult::Event(Event {
        ts,
        kind: EventKind::CombatantInfo { guid, spec, ilvl, talents, gear, buffs },
    })
}

/// `[casterGUID,spellId,stacks, ...]`, one flat list.
fn parse_buffs(tok: &str) -> Vec<u32> {
    tokenize(strip_outer(tok))
        .iter()
        .skip(1)
        .step_by(3)
        .filter_map(|t| int_field(t).and_then(|id| u32::try_from(id).ok()).filter(|&id| id > 0))
        .collect()
}

/// Max `units[].talents` rows per the contract (`sidequest_common.schemas.pulls`): generous for every real
/// talent tree, small enough to bound the row never growing unbounded on a malformed line.
const MAX_TALENTS: usize = 64;

/// `[(nodeId,entryId,rank), ...]` from `COMBATANT_INFO`'s talent list. Validated per the contract
/// (`nodeId >= 1`, `rank` 1..=5) and deduped by `nodeId` (first occurrence wins): a malformed or duplicate
/// triple is dropped rather than failing the whole line, since the rest of `COMBATANT_INFO` is still useful.
fn parse_talents(tok: &str) -> Vec<TalentRow> {
    let inner = strip_outer(tok);
    if inner.trim().is_empty() {
        return Vec::new();
    }
    let mut seen_nodes = std::collections::HashSet::new();
    let mut rows = Vec::new();
    for entry in tokenize(inner) {
        if rows.len() >= MAX_TALENTS {
            break;
        }
        let fields = tokenize(strip_outer(&entry));
        if fields.len() < 3 {
            continue;
        }
        let (Some(node_id), Some(entry_id), Some(rank)) =
            (int_field(&fields[0]), int_field(&fields[1]), int_field(&fields[2]))
        else {
            continue;
        };
        if node_id < 1 || entry_id < 0 || !(1..=5).contains(&rank) {
            continue;
        }
        let node_id = node_id as u32;
        if !seen_nodes.insert(node_id) {
            continue; // keep the first occurrence of a node, same as the contract's uniqueness requirement
        }
        rows.push((node_id, entry_id as u32, rank as u8));
    }
    rows
}

fn starts_nested(tok: &str) -> bool {
    tok.trim_start().starts_with('[') || tok.trim_start().starts_with('(')
}

fn strip_outer(s: &str) -> &str {
    let s = s.trim();
    if s.len() >= 2
        && ((s.starts_with('[') && s.ends_with(']')) || (s.starts_with('(') && s.ends_with(')')))
    {
        &s[1..s.len() - 1]
    } else {
        s
    }
}

/// Mean item level of a `COMBATANT_INFO` gear list `[(itemID, ilvl, (..), (..), (..)), ...]` (19 slots),
/// leaving out empty slots (itemID 0), the shirt (slot 3) and the tabard (slot 18) from the mean -- but
/// still returning those slots' own `(slot, itemId, enchantId)` row if occupied, same as every other slot.
const COSMETIC_SLOTS: [usize; 2] = [3, 18];

/// Parses one `COMBATANT_INFO` gear list into its mean item level (as before, unaffected by this change)
/// and `(slot, itemId, enchantId)` rows per the contract (`slot` 1..=19, nonzero items only). `slot` is
/// `i + 1`: the list's 0-based position mirrors WoW's `INVSLOT_*` order 1-19 exactly.
fn parse_gear(tok: &str) -> (Option<f64>, Vec<GearRow>) {
    let inner = strip_outer(tok);
    if inner.trim().is_empty() {
        return (None, Vec::new());
    }
    let slots = tokenize(inner);
    let mut sum = 0.0;
    let mut n: u32 = 0;
    let mut rows = Vec::new();
    for (i, slot) in slots.iter().enumerate().take(19) {
        let fields = tokenize(strip_outer(slot));
        if fields.len() < 2 {
            continue;
        }
        let item_id = int_field(&fields[0]).unwrap_or(0);
        if item_id == 0 {
            continue;
        }
        if !COSMETIC_SLOTS.contains(&i)
            && let Some(ilvl) = float_field(&fields[1])
        {
            sum += ilvl;
            n += 1;
        }
        let enchant_id = fields
            .get(2)
            .map(|f| strip_outer(f))
            .and_then(|e| tokenize(e).first().and_then(|t| int_field(t)))
            .unwrap_or(0)
            .max(0) as u32;
        rows.push((i as u8 + 1, item_id as u32, enchant_id));
    }
    let mean_ilvl = if n == 0 { None } else { Some(sum / f64::from(n)) };
    (mean_ilvl, rows)
}

fn parse_base(tokens: &[String]) -> Option<(Base, &[String])> {
    if tokens.len() < 8 {
        return None;
    }
    let base = Base {
        src_guid: guid_field(&tokens[0]),
        src_name: str_field(&tokens[1]),
        src_flags: hex_flags(&tokens[2]),
        src_raid_flags: hex_flags(&tokens[3]),
        dst_guid: guid_field(&tokens[4]),
        dst_name: str_field(&tokens[5]),
        dst_flags: hex_flags(&tokens[6]),
        dst_raid_flags: hex_flags(&tokens[7]),
    };
    Some((base, &tokens[8..]))
}

fn parse_spell(tokens: &[String]) -> Option<(SpellInfo, &[String])> {
    if tokens.len() < 3 {
        return None;
    }
    let id = int_field(&tokens[0]).unwrap_or(0).max(0) as u64;
    let name = str_field(&tokens[1]).unwrap_or_default();
    let school = int_field(&tokens[2]).unwrap_or(0).max(0) as u32;
    Some((SpellInfo { id, name, school }, &tokens[3..]))
}

/// Advanced block field offsets within the 19-field block.
const ADV_LEN: usize = 19;
const ADV_POS_X: usize = 14;
const ADV_POS_Y: usize = 15;
const ADV_UI_MAP_ID: usize = 16;
const ADV_FACING: usize = 17;
const ADV_LEVEL: usize = 18;

/// The 19-field advanced block, detected by shape: `posX`/`posY`/`facing` are decimals (contain `.`).
fn try_adv(tokens: &[String]) -> Option<(Advanced, &[String])> {
    if tokens.len() < ADV_LEN {
        return None;
    }
    let blk = &tokens[..ADV_LEN];
    if !(is_decimal(&blk[ADV_POS_X]) && is_decimal(&blk[ADV_POS_Y]) && is_decimal(&blk[ADV_FACING]))
    {
        return None;
    }
    let adv = Advanced {
        info_guid: guid_field(&blk[0]),
        owner_guid: guid_field(&blk[1]),
        cur_hp: int_field(&blk[2]).unwrap_or(0),
        max_hp: int_field(&blk[3]).unwrap_or(0),
        pos_x: float_field(&blk[ADV_POS_X]).unwrap_or(0.0),
        pos_y: float_field(&blk[ADV_POS_Y]).unwrap_or(0.0),
        ui_map_id: int_field(&blk[ADV_UI_MAP_ID]).unwrap_or(0).max(0) as u32,
        facing: float_field(&blk[ADV_FACING]).unwrap_or(0.0),
        level: float_field(&blk[ADV_LEVEL]).unwrap_or(0.0),
    };
    Some((adv, &tokens[ADV_LEN..]))
}

fn is_decimal(tok: &str) -> bool {
    let t = unquote(tok);
    t.contains('.') && t.replace(['.', '-'], "").chars().all(|c| c.is_ascii_digit())
}

fn parse_cleu(ts: NaiveDateTime, name: &str, tokens: &[String]) -> LineResult {
    let Some((base, rest)) = parse_base(tokens) else {
        return LineResult::Bad;
    };
    match name {
        "UNIT_DIED" => LineResult::Event(Event { ts, kind: EventKind::UnitDied { base } }),
        "SPELL_SUMMON" => LineResult::Event(Event { ts, kind: EventKind::Summon { base } }),
        "SWING_DAMAGE" => parse_swing_damage(ts, "SWING_DAMAGE", base, rest),
        "SWING_DAMAGE_LANDED" => parse_swing_damage(ts, "SWING_DAMAGE_LANDED", base, rest),
        "SPELL_DAMAGE" | "SPELL_PERIODIC_DAMAGE" | "RANGE_DAMAGE" | "DAMAGE_SHIELD" => {
            parse_spell_damage(ts, base, rest)
        }
        "ENVIRONMENTAL_DAMAGE" => parse_env_damage(ts, base, rest),
        "SPELL_HEAL" | "SPELL_PERIODIC_HEAL" => parse_spell_heal(ts, base, rest),
        "SPELL_CAST_START" => parse_cast_start(ts, base, rest),
        "SPELL_CAST_SUCCESS" => parse_cast_success(ts, base, rest),
        "SPELL_INTERRUPT" => parse_interrupt_or_dispel(ts, base, rest, false),
        "SPELL_DISPEL" => parse_interrupt_or_dispel(ts, base, rest, true),
        "SPELL_AURA_APPLIED" => parse_aura(ts, base, rest, AuraAction::Applied),
        "SPELL_AURA_APPLIED_DOSE" => parse_aura(ts, base, rest, AuraAction::AppliedDose),
        "SPELL_AURA_REFRESH" => parse_aura(ts, base, rest, AuraAction::Refresh),
        "SPELL_AURA_REMOVED" => parse_aura(ts, base, rest, AuraAction::Removed),
        "SPELL_AURA_REMOVED_DOSE" => parse_aura(ts, base, rest, AuraAction::RemovedDose),
        "SPELL_AURA_BROKEN" | "SPELL_AURA_BROKEN_SPELL" => {
            parse_aura(ts, base, rest, AuraAction::Removed)
        }
        // SWING_MISSED, SPELL_MISSED, RANGE_MISSED, DAMAGE_SHIELD_MISSED, SPELL_CAST_FAILED,
        // SPELL_ENERGIZE/_PERIODIC_ENERGIZE, SPELL_DRAIN, SPELL_ABSORBED, SPELL_EXTRA_ATTACKS,
        // SPELL_CREATE, MAP_CHANGE, PARTY_KILL, CHALLENGE_MODE_*: known but not needed for PullSummary v1.
        _ => LineResult::Ignored,
    }
}

// V22: effective, raw, overkill, school, resisted, blocked, absorbed, crit, glancing, crushing.
fn mitigation(fields: &[String], melee: bool) -> Mitigation {
    let amount = |i: usize| int_field(&fields[i]).unwrap_or(0).max(0) as u64;
    Mitigation {
        resisted: amount(4),
        blocked: amount(5),
        absorbed: amount(6),
        melee_hits: u64::from(melee),
    }
}

fn parse_swing_damage(
    ts: NaiveDateTime,
    raw: &'static str,
    base: Base,
    rest: &[String],
) -> LineResult {
    let Some((adv, rest2)) = try_adv(rest) else {
        return LineResult::Bad;
    };
    if rest2.len() < 10 {
        return LineResult::Bad;
    }
    let amount = int_field(&rest2[0]).unwrap_or(0);
    let overkill = int_field(&rest2[2]).unwrap_or(-1);
    let spell = SpellInfo { id: MELEE_SPELL_ID, name: MELEE_SPELL_NAME.to_owned(), school: 1 };
    LineResult::Event(Event {
        ts,
        kind: EventKind::Damage {
            base,
            spell,
            adv: Some(adv),
            amount,
            overkill,
            mitigation: mitigation(rest2, true),
            raw,
        },
    })
}

fn parse_spell_damage(ts: NaiveDateTime, base: Base, rest: &[String]) -> LineResult {
    let Some((spell, rest1)) = parse_spell(rest) else {
        return LineResult::Bad;
    };
    let Some((adv, rest2)) = try_adv(rest1) else {
        return LineResult::Bad;
    };
    if rest2.len() < 10 {
        return LineResult::Bad;
    }
    let amount = int_field(&rest2[0]).unwrap_or(0);
    let overkill = int_field(&rest2[2]).unwrap_or(-1);
    LineResult::Event(Event {
        ts,
        kind: EventKind::Damage {
            base,
            spell,
            adv: Some(adv),
            amount,
            overkill,
            mitigation: mitigation(rest2, false),
            raw: "SPELL_DAMAGE",
        },
    })
}

fn parse_env_damage(ts: NaiveDateTime, base: Base, rest: &[String]) -> LineResult {
    let Some((adv, rest1)) = try_adv(rest) else {
        return LineResult::Bad;
    };
    if rest1.is_empty() {
        return LineResult::Bad;
    }
    let env_type = str_field(&rest1[0]).unwrap_or_else(|| "Environment".to_owned());
    let rest2 = &rest1[1..];
    if rest2.len() < 10 {
        return LineResult::Bad;
    }
    let amount = int_field(&rest2[0]).unwrap_or(0);
    let overkill = int_field(&rest2[2]).unwrap_or(-1);
    let spell = SpellInfo { id: 0, name: env_type, school: 0 };
    LineResult::Event(Event {
        ts,
        kind: EventKind::Damage {
            base,
            spell,
            adv: Some(adv),
            amount,
            overkill,
            mitigation: mitigation(rest2, false),
            raw: "ENVIRONMENTAL_DAMAGE",
        },
    })
}

fn parse_spell_heal(ts: NaiveDateTime, base: Base, rest: &[String]) -> LineResult {
    let Some((spell, rest1)) = parse_spell(rest) else {
        return LineResult::Bad;
    };
    let Some((adv, rest2)) = try_adv(rest1) else {
        return LineResult::Bad;
    };
    if rest2.len() < 5 {
        return LineResult::Bad;
    }
    let amount = int_field(&rest2[0]).unwrap_or(0);
    let overhealing = int_field(&rest2[2]).unwrap_or(0);
    LineResult::Event(Event {
        ts,
        kind: EventKind::Heal { base, spell, adv: Some(adv), amount, overhealing },
    })
}

fn parse_cast_start(ts: NaiveDateTime, base: Base, rest: &[String]) -> LineResult {
    let Some((spell, _)) = parse_spell(rest) else {
        return LineResult::Bad;
    };
    LineResult::Event(Event { ts, kind: EventKind::CastStart { base, spell } })
}

fn parse_cast_success(ts: NaiveDateTime, base: Base, rest: &[String]) -> LineResult {
    let Some((spell, rest1)) = parse_spell(rest) else {
        return LineResult::Bad;
    };
    let adv = try_adv(rest1).map(|(adv, _)| adv);
    LineResult::Event(Event { ts, kind: EventKind::CastSuccess { base, spell, adv } })
}

fn parse_interrupt_or_dispel(
    ts: NaiveDateTime,
    base: Base,
    rest: &[String],
    dispel: bool,
) -> LineResult {
    let Some((spell, rest1)) = parse_spell(rest) else {
        return LineResult::Bad;
    };
    if rest1.len() < 3 {
        return LineResult::Bad;
    }
    let extra_spell_id = int_field(&rest1[0]).unwrap_or(0).max(0) as u64;
    let extra_spell_name = str_field(&rest1[1]).unwrap_or_default();
    let kind = if dispel {
        EventKind::Dispel { base, spell, extra_spell_id, extra_spell_name }
    } else {
        EventKind::Interrupt { base, spell, extra_spell_id, extra_spell_name }
    };
    LineResult::Event(Event { ts, kind })
}

/// Which `SPELL_AURA_*` event a `CLEU` line carries; dose and refresh variants are kept distinct from a
/// real application or removal so the summarizer never opens or closes a debuff window for one.
enum AuraAction {
    Applied,
    AppliedDose,
    Refresh,
    Removed,
    RemovedDose,
}

fn parse_aura(ts: NaiveDateTime, base: Base, rest: &[String], action: AuraAction) -> LineResult {
    let Some((spell, rest1)) = parse_spell(rest) else {
        return LineResult::Bad;
    };
    let aura_type = rest1.first().and_then(|t| str_field(t)).unwrap_or_default();
    let kind = match action {
        AuraAction::Applied => EventKind::AuraApplied { base, spell, aura_type, dose: false },
        AuraAction::AppliedDose => EventKind::AuraApplied { base, spell, aura_type, dose: true },
        AuraAction::Refresh => EventKind::AuraRefresh { base, spell, aura_type },
        AuraAction::Removed => EventKind::AuraRemoved { base, spell, aura_type, dose: false },
        AuraAction::RemovedDose => EventKind::AuraRemoved { base, spell, aura_type, dose: true },
    };
    LineResult::Event(Event { ts, kind })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_header_with_build_version() {
        let line = "11/16/2026 22:58:27.3961  COMBAT_LOG_VERSION,22,ADVANCED_LOG_ENABLED,1,BUILD_VERSION,1.60.1,PROJECT_ID,18";
        match parse_line(line) {
            LineResult::Event(Event {
                kind: EventKind::Header { version, build, advanced },
                ..
            }) => {
                assert_eq!(version, 22);
                assert_eq!(build.as_deref(), Some("1.60.1"));
                assert_eq!(advanced, Some(true));
            }
            other => panic!("expected header, got {other:?}"),
        }
    }

    #[test]
    fn parses_time_with_utc_offset() {
        // The client's December 2026 format: three fraction digits and the UTC offset in hours.
        let line = r#"12/14/2026 21:01:07.813-6  ENCOUNTER_START,1084,"Onyxia",9,40,249"#;
        match parse_line(line) {
            LineResult::Event(Event {
                ts,
                kind: EventKind::EncounterStart { encounter_id, .. },
            }) => {
                assert_eq!(encounter_id, 1084);
                assert_eq!(ts.to_string(), "2026-12-14 21:01:07.813");
            }
            other => panic!("expected encounter start, got {other:?}"),
        }
        let east = r#"12/14/2026 21:01:07.813+10  ENCOUNTER_END,1084,"Onyxia",9,40,0,134358"#;
        assert!(matches!(parse_line(east), LineResult::Event(_)));
    }

    #[test]
    fn parses_zone_change_with_quoted_name() {
        let line = r#"11/16/2026 22:58:27.3961  ZONE_CHANGE,33,"Shadowfang Keep",1"#;
        match parse_line(line) {
            LineResult::Event(Event {
                kind: EventKind::ZoneChange { instance_id, zone_name, difficulty_id },
                ..
            }) => {
                assert_eq!(instance_id, Some(33));
                assert_eq!(zone_name.as_deref(), Some("Shadowfang Keep"));
                assert_eq!(difficulty_id, Some(1));
            }
            other => panic!("expected zone change, got {other:?}"),
        }
    }

    #[test]
    fn parses_encounter_start_and_end() {
        let start =
            r#"11/16/2026 23:42:58.2231  ENCOUNTER_START,2753,"Fenrus the Devourer",1,5,33"#;
        match parse_line(start) {
            LineResult::Event(Event {
                kind:
                    EventKind::EncounterStart {
                        encounter_id,
                        name,
                        difficulty,
                        group_size,
                        instance_id,
                    },
                ..
            }) => {
                assert_eq!(encounter_id, 2753);
                assert_eq!(name, "Fenrus the Devourer");
                assert_eq!(difficulty, 1);
                assert_eq!(group_size, 5);
                assert_eq!(instance_id, 33);
            }
            other => panic!("expected encounter start, got {other:?}"),
        }
        let end =
            r#"11/16/2026 23:43:18.5361  ENCOUNTER_END,2753,"Fenrus the Devourer",1,5,1,20298"#;
        match parse_line(end) {
            LineResult::Event(Event {
                kind: EventKind::EncounterEnd { success, fight_time_ms, .. },
                ..
            }) => {
                assert!(success);
                assert_eq!(fight_time_ms, 20298);
            }
            other => panic!("expected encounter end, got {other:?}"),
        }
    }

    #[test]
    fn parses_swing_damage_as_melee() {
        let line = "11/16/2026 23:40:46.7871  SWING_DAMAGE,Creature-0-7102-33-86563-3859-0001FB7D8B,\"Shadowfang Ragetooth\",0x10a48,0x80000000,Player-1000-00000001,\"Player1-Realm-Normal-EU\",0x512,0x80000000,Creature-0-7102-33-86563-3859-0001FB7D8B,0000000000000000,2538,2538,101,0,1002,0,0,0,1,0,0,0,-131.62,2179.69,0,2.8049,24,36,72,-1,1,0,0,0,nil,nil,nil";
        match parse_line(line) {
            LineResult::Event(Event {
                kind: EventKind::Damage { spell, amount, adv, raw, .. },
                ..
            }) => {
                assert_eq!(spell.id, 1);
                assert_eq!(spell.name, "Melee");
                assert_eq!(amount, 36);
                assert_eq!(raw, "SWING_DAMAGE");
                let adv = adv.expect("advanced block");
                assert_eq!(adv.cur_hp, 2538);
                assert!((adv.pos_x - -131.62).abs() < 0.01);
            }
            other => panic!("expected damage, got {other:?}"),
        }
    }

    #[test]
    fn parses_combatant_info_spec_and_ilvl() {
        let line = "11/16/2026 23:42:58.2231  COMBATANT_INFO,Player-1000-00000002,0,57,78,92,58,73,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,792,1484,[(104944,129604,1),(104938,129598,5),(104946,129606,2),(104948,129608,2),(104941,129601,2),(104940,129600,3)],(0,0,0,0),[(0,0,(),(),()),(0,0,(),(),()),(5404,23,(),(),()),(0,0,(),(),()),(5317,25,(8481,0,0),(),()),(5355,28,(),(),()),(6480,20,(8481,0,0),(),()),(252425,15,(15,0,0),(),()),(15453,18,(),(),()),(4253,27,(8481,0,0),(),()),(5351,20,(),(),()),(11993,22,(),(12730),()),(0,0,(),(),()),(0,0,(),(),()),(2316,22,(),(),()),(6505,24,(),(),()),(0,0,(),(),()),(263411,16,(),(),()),(0,0,(),(),())],[Creature-0-6843-1-41218-10719-00007B7A52,16609,1,Player-1000-00000002,1304594,1],1,0,0,0";
        match parse_line(line) {
            LineResult::Event(Event {
                kind: EventKind::CombatantInfo { guid, spec, ilvl, talents, gear, buffs },
                ..
            }) => {
                assert_eq!(guid, "Player-1000-00000002");
                assert_eq!(spec, Some(1484));
                let ilvl = ilvl.expect("ilvl");
                assert!((ilvl - 21.666_666_666_666_668).abs() < 0.001, "ilvl={ilvl}");
                assert_eq!(
                    talents,
                    vec![
                        (104944, 129604, 1),
                        (104938, 129598, 5),
                        (104946, 129606, 2),
                        (104948, 129608, 2),
                        (104941, 129601, 2),
                        (104940, 129600, 3),
                    ]
                );
                // Only nonzero-item slots are kept; slot is the 1-based WoW inventory slot (0-based index + 1).
                assert_eq!(
                    gear.len(),
                    12,
                    "12 of the 19 slots have a nonzero item in this fixture"
                );
                assert_eq!(gear[0], (3, 5404, 0), "slot 3 (shoulder), no enchant");
                assert_eq!(gear[1], (5, 5317, 8481), "slot 5 (chest), enchant 8481");
                assert_eq!(gear[7], (11, 5351, 0), "slot 11 (finger1), no enchant");
                assert!(gear.iter().all(|&(slot, item, _)| (1..=19).contains(&slot) && item > 0));
                assert_eq!(
                    buffs.expect("buffs")[0],
                    16609,
                    "the caster and the stacks are skipped"
                );
            }
            other => panic!("expected combatant info, got {other:?}"),
        }
    }

    #[test]
    fn combatant_info_without_talents_or_gear_is_still_parsed() {
        // An older/minimal log shape (or a line truncated before the nested lists): spec/ilvl/talents/gear
        // all come back empty rather than failing the whole line.
        let line = "11/16/2026 23:42:58.2231  COMBATANT_INFO,Player-1000-00000002,0,57,78";
        match parse_line(line) {
            LineResult::Event(Event {
                kind: EventKind::CombatantInfo { guid, spec, ilvl, talents, gear, buffs },
                ..
            }) => {
                assert_eq!(guid, "Player-1000-00000002");
                assert_eq!(spec, None);
                assert_eq!(ilvl, None);
                assert!(talents.is_empty());
                assert!(gear.is_empty());
                assert_eq!(buffs, None);
            }
            other => panic!("expected combatant info, got {other:?}"),
        }
    }

    #[test]
    fn parse_talents_drops_invalid_and_duplicate_entries() {
        // nodeId 0 is invalid (contract: nodeId >= 1), rank 0 and rank 6 are out of the contract's 1..=5
        // range, and the second (999,1,2) repeats node 999 (first occurrence wins).
        let rows = parse_talents("[(999,1,1),(0,1,1),(100,1,0),(200,1,6),(999,1,2)]");
        assert_eq!(rows, vec![(999, 1, 1)]);
    }

    #[test]
    fn parse_talents_caps_at_max_talents() {
        let entries: Vec<String> = (1..=100).map(|n| format!("({n},1,1)")).collect::<Vec<_>>();
        let rows = parse_talents(&format!("[{}]", entries.join(",")));
        assert_eq!(rows.len(), MAX_TALENTS);
    }

    #[test]
    fn parse_gear_skips_empty_slots_and_reads_enchant_ids() {
        let (ilvl, rows) = parse_gear("[(0,0,(),(),()),(1234,20,(8481,0,0),(),()),(0,0,(),(),())]");
        assert_eq!(ilvl, Some(20.0));
        assert_eq!(rows, vec![(2, 1234, 8481)]);
    }

    #[test]
    fn unit_died_has_no_advanced_block() {
        let line = "11/16/2026 23:20:10.7941  UNIT_DIED,0000000000000000,nil,0x80000000,0x80000000,Creature-0-7102-33-86563-3886-00007B7D8B,\"Razorclaw the Butcher\",0x10a48,0x80000000,0";
        match parse_line(line) {
            LineResult::Event(Event { kind: EventKind::UnitDied { base }, .. }) => {
                assert_eq!(base.src_guid, None);
                assert_eq!(base.dst_name.as_deref(), Some("Razorclaw the Butcher"));
            }
            other => panic!("expected unit died, got {other:?}"),
        }
    }

    #[test]
    fn npc_id_extracted_from_guid() {
        assert_eq!(npc_id_from_guid("Creature-0-7101-1-3996-4127-0000778A91"), Some(4127));
        assert_eq!(npc_id_from_guid("Player-1000-00000001"), None);
    }

    #[test]
    fn player_names_split_into_name_and_surname() {
        assert_eq!(player_short_name("Legs-Behindhead-Normal-US"), "Legs");
        assert_eq!(player_surname("Legs-Behindhead-Normal-US").as_deref(), Some("Behindhead"));
        assert_eq!(player_short_name("Coffee"), "Coffee");
        assert_eq!(player_surname("Coffee"), None);
        assert_eq!(player_surname("Coffee-Dreamscythe-US"), None, "a realm isn't a surname");
        assert_eq!(player_surname("Coffee--Normal-US"), None);
    }

    #[test]
    fn truncated_base_fields_are_bad_not_a_panic() {
        assert_eq!(parse_line("11/16/2026 23:20:10.7941  SWING_DAMAGE,Player-1"), LineResult::Bad);
    }

    #[test]
    fn garbage_line_is_bad() {
        assert_eq!(parse_line("this is not a combat log line"), LineResult::Bad);
    }

    #[test]
    fn blank_line_is_ignored_not_bad() {
        assert_eq!(parse_line(""), LineResult::Ignored);
        assert_eq!(parse_line("   "), LineResult::Ignored);
    }

    #[test]
    fn parses_aura_refresh_and_dose_events_distinctly() {
        let refresh = "11/16/2026 23:20:02.1431  SPELL_AURA_REFRESH,Player-1,\"P1-R-N-EU\",0x512,0x80000000,Creature-0-1-1-1-999-00000001,\"Boss\",0x10a48,0x80000000,20300,\"Judgement\",0x2,DEBUFF";
        match parse_line(refresh) {
            LineResult::Event(Event { kind: EventKind::AuraRefresh { aura_type, .. }, .. }) => {
                assert_eq!(aura_type, "DEBUFF");
            }
            other => panic!("expected aura refresh, got {other:?}"),
        }

        let applied_dose = "11/16/2026 23:20:02.1431  SPELL_AURA_APPLIED_DOSE,Player-1,\"P1-R-N-EU\",0x512,0x80000000,Player-1,\"P1-R-N-EU\",0x512,0x80000000,1299038,\"Plainsrunning\",0x1,BUFF,2";
        match parse_line(applied_dose) {
            LineResult::Event(Event { kind: EventKind::AuraApplied { dose, .. }, .. }) => {
                assert!(dose, "APPLIED_DOSE must be flagged as a dose, not a fresh application");
            }
            other => panic!("expected aura applied, got {other:?}"),
        }

        let removed_dose = "11/16/2026 23:20:02.1431  SPELL_AURA_REMOVED_DOSE,Player-1,\"P1-R-N-EU\",0x512,0x80000000,Player-1,\"P1-R-N-EU\",0x512,0x80000000,1299038,\"Plainsrunning\",0x1,BUFF,1";
        match parse_line(removed_dose) {
            LineResult::Event(Event { kind: EventKind::AuraRemoved { dose, .. }, .. }) => {
                assert!(dose, "REMOVED_DOSE must be flagged as a dose, not a full removal");
            }
            other => panic!("expected aura removed, got {other:?}"),
        }

        let broken = "11/16/2026 23:20:02.1431  SPELL_AURA_BROKEN_SPELL,Creature-0-1-1-1-999-00000001,\"Boss\",0x10a48,0x80000000,Player-1,\"P1-R-N-EU\",0x512,0x80000000,1,\"Polymorph\",0x1,DEBUFF,2,\"Fireball\"";
        match parse_line(broken) {
            LineResult::Event(Event { kind: EventKind::AuraRemoved { dose, .. }, .. }) => {
                assert!(!dose, "a broken aura is a full removal, not a dose change");
            }
            other => panic!("expected aura removed, got {other:?}"),
        }
    }

    #[test]
    fn quoted_string_with_embedded_comma_does_not_split() {
        // A hypothetical name with a comma; the parser must not treat it as a field boundary.
        let line = r#"11/16/2026 23:20:10.7941  ZONE_CHANGE,33,"Keep, The",1"#;
        match parse_line(line) {
            LineResult::Event(Event { kind: EventKind::ZoneChange { zone_name, .. }, .. }) => {
                assert_eq!(zone_name.as_deref(), Some("Keep, The"));
            }
            other => panic!("expected zone change, got {other:?}"),
        }
    }
}
