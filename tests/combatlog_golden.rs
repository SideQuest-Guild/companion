//! Acceptance test: feeds the real, anonymized fixture logs (`tests/fixtures/combatlog/`, from the MIT
//! sylvanai project) through the actual [`Tailer`] -- appended to a temp file in chunks, exactly like WoW
//! writing live -- then through the parser and segmenter, and checks the resulting `PullSummary` against
//! facts verified in `docs/combat-log-format.md` and the shared contract (`local://pull-review-contract.md`).

use std::io::Write as _;
use std::time::{Duration, Instant};

use sidequest_companion::combatlog::parser::{self, LineResult};
use sidequest_companion::combatlog::segmenter::Segmenter;
use sidequest_companion::combatlog::tailer::Tailer;
use sidequest_companion::combatlog::types::PullSummary;

/// Writes `content` to `path` in a handful of byte chunks (not line-aligned), polling the tailer after each
/// chunk, exactly as the acceptance criteria describes.
fn feed_through_tailer(content: &[u8]) -> Vec<PullSummary> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("WoWCombatLog-121126_201500.txt");
    std::fs::write(&path, b"").unwrap();

    let mut tailer = Tailer::new(dir.path().to_owned());
    tailer.poll().unwrap(); // attach at EOF of the empty file

    let mut segmenter = Segmenter::new("0.9.0-test", "WoWCombatLog-121126_201500.txt");
    let mut closed = Vec::new();
    let mut bad_lines = 0u64;

    const CHUNKS: usize = 7;
    let chunk_size = content.len().div_ceil(CHUNKS);
    for chunk in content.chunks(chunk_size) {
        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
            f.write_all(chunk).unwrap();
        }
        let result = tailer.poll().unwrap();
        for line in result.lines {
            match parser::parse_line(&line) {
                LineResult::Event(event) => closed.extend(segmenter.feed(event)),
                LineResult::Ignored => {}
                LineResult::Bad => bad_lines += 1,
            }
        }
    }
    // Nothing left to flush via wall-clock time without sleeping: fast-forward the segmenter's watchdog
    // clock instead, closing any pull whose tail already elapsed within the fixture's own timestamps.
    if let Some(pull) = segmenter.tick(Instant::now() + Duration::from_secs(10)) {
        closed.push(pull);
    }
    assert_eq!(bad_lines, 0, "a real, verified-format fixture must not produce bad lines");
    closed
}

fn gzip(json: &[u8]) -> Vec<u8> {
    use flate2::Compression;
    use flate2::write::GzEncoder;
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(json).unwrap();
    encoder.finish().unwrap()
}

#[test]
fn acl_on_dungeon_boss_yields_one_pull_for_fenrus_the_devourer() {
    let content = std::fs::read("tests/fixtures/combatlog/acl_on_dungeon_boss.txt").unwrap();
    let pulls = feed_through_tailer(&content);
    assert_eq!(
        pulls.len(),
        1,
        "exactly one PullSummary for the one ENCOUNTER_START..END in this fixture"
    );
    let pull = &pulls[0];

    assert_eq!(pull.v, 1);
    assert_eq!(pull.encounter.name, "Fenrus the Devourer");
    assert_eq!(pull.encounter.difficulty, 1);
    assert_eq!(pull.encounter.group_size, 5);
    assert_eq!(pull.encounter.instance_id, 33);
    assert!(pull.encounter.success);
    assert_eq!(pull.encounter.fight_ms, 20298);
    assert_eq!(pull.boss_hp_pct_end, Some(0.0), "a kill reports 0% per the contract");
    assert_eq!(pull.source.build, "1.60.1");
    assert!(pull.events_parsed > 0);

    let boss = pull.units.iter().find(|u| u.name == "Fenrus the Devourer");
    assert!(boss.is_some(), "the boss unit must be present");
    assert_eq!(boss.unwrap().kind, sidequest_companion::combatlog::types::UnitKind::Boss);

    let players: Vec<_> = pull
        .units
        .iter()
        .filter(|u| u.kind == sidequest_companion::combatlog::types::UnitKind::Player)
        .collect();
    assert_eq!(players.len(), 5, "the fixture has 5 COMBATANT_INFO lines, one per party member");
    assert!(
        players.iter().all(|p| p.spec_id.is_some()),
        "every player should have a spec from COMBATANT_INFO"
    );
    assert!(
        players.iter().all(|p| p.talents.as_ref().is_some_and(|t| !t.is_empty())),
        "every player should have talents from COMBATANT_INFO"
    );
    assert!(
        players.iter().all(|p| p.gear.as_ref().is_some_and(|g| !g.is_empty())),
        "every player should have gear from COMBATANT_INFO"
    );
    for player in &players {
        for &(node_id, _entry_id, rank) in player.talents.as_ref().unwrap() {
            assert!(node_id >= 1 && (1..=5).contains(&rank), "talent row out of contract bounds");
        }
        for &(slot, item_id, _enchant_id) in player.gear.as_ref().unwrap() {
            assert!((1..=19).contains(&slot) && item_id > 0, "gear row out of contract bounds");
        }
    }

    let player_casts = pull.player_casts.as_ref().expect("populated for a fresh capture");
    assert!(!player_casts.is_empty(), "the fixture has real SPELL_CAST_SUCCESS lines from players");
    assert!(!pull.player_casts_truncated);
    for cast in player_casts {
        assert!(cast.spell_id > 0, "contract requires spell_id > 0");
        assert!(cast.unit < pull.units.len());
        assert_eq!(
            pull.units[cast.unit].kind,
            sidequest_companion::combatlog::types::UnitKind::Player,
            "player_casts is players only"
        );
    }
    assert!(
        player_casts.windows(2).all(|w| w[0].t <= w[1].t),
        "player_casts must stay in cast order"
    );

    // The heal's advanced block names its recipient, not the totem or its owner.
    let shaman = pull.units.iter().position(|u| u.name == "Player4").unwrap();
    assert_eq!(pull.units[shaman].surname.as_deref(), Some("Realm"), "the log's second name part");
    let (totem, unit) =
        pull.units.iter().enumerate().find(|(_, u)| u.name == "Healing Stream Totem").unwrap();
    assert_eq!(unit.kind, sidequest_companion::combatlog::types::UnitKind::Pet);
    assert_eq!(unit.owner, Some(shaman));
    assert!(pull.totals.iter().any(|t| t.unit == totem && t.healing_done > 0));

    assert!(!pull.boss_hp.is_empty(), "the boss took damage, so boss_hp should have samples");
    assert!(!pull.tracks.units.is_empty(), "at least one unit's position should have been tracked");

    // The fixture's one hostile-on-player debuff in this segment ("Arugal's Gift") is removed without a
    // matching applied (applied before ENCOUNTER_START), so it must not fabricate a window out of nothing;
    // the field itself must still be populated (an empty array, not `None`) for a fresh capture.
    assert_eq!(
        pull.debuff_windows.as_ref().map(Vec::len),
        Some(0),
        "no in-segment application exists to pair with a window in this fixture"
    );

    let json = serde_json::to_vec(pull).unwrap();
    let gzipped = gzip(&json);
    assert!(gzipped.len() <= 2 * 1024 * 1024, "must fit the contract's 2 MiB gzip limit");
    assert!(json.len() <= 16 * 1024 * 1024, "must fit the contract's 16 MiB decoded limit");
    eprintln!(
        "acl_on_dungeon_boss.txt: PullSummary json={} bytes, gzip={} bytes",
        json.len(),
        gzipped.len()
    );
}

#[test]
fn boss_tail_fixture_yields_one_pull_with_end_before_killing_blow() {
    let content = std::fs::read("tests/fixtures/combatlog/forever_sfk_boss_tail.txt").unwrap();
    let pulls = feed_through_tailer(&content);
    assert_eq!(pulls.len(), 1, "exactly one PullSummary even though END precedes the killing blow");
    let pull = &pulls[0];

    assert_eq!(pull.encounter.name, "Razorclaw the Butcher");
    assert_eq!(pull.encounter.difficulty, 1);
    assert_eq!(pull.encounter.group_size, 5);
    assert!(pull.encounter.success);
    assert_eq!(pull.encounter.fight_ms, 11250);
    assert_eq!(pull.boss_hp_pct_end, Some(0.0));

    let players: Vec<_> = pull
        .units
        .iter()
        .filter(|u| u.kind == sidequest_companion::combatlog::types::UnitKind::Player)
        .collect();
    assert_eq!(players.len(), 5, "the fixture has 5 COMBATANT_INFO lines, one per party member");
    assert!(players.iter().all(|p| p.talents.as_ref().is_some_and(|t| !t.is_empty())));
    assert!(players.iter().all(|p| p.gear.as_ref().is_some_and(|g| !g.is_empty())));
    assert!(pull.player_casts.as_ref().is_some_and(|c| !c.is_empty()));

    let json = serde_json::to_vec(pull).unwrap();
    let gzipped = gzip(&json);
    assert!(gzipped.len() <= 2 * 1024 * 1024, "must fit the contract's 2 MiB gzip limit");
    assert!(json.len() <= 16 * 1024 * 1024, "must fit the contract's 16 MiB decoded limit");

    // UNIT_DIED for the boss lands a few ms after END; the 2s tail must have kept it in the segment, so no
    // group member's death near the end is lost either (the boss's own death isn't reported as a `Death` row
    // -- those are group members only -- but the tail-inclusion is what the segmenter unit tests check
    // directly; here we just confirm the pull closed with the correct success/fight_ms from END).
    assert!(pull.events_parsed > 0);
}
