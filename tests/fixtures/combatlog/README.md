# Fixture provenance

`acl_on_dungeon_boss.txt` and `forever_sfk_boss_tail.txt` are copied unmodified from the
[sylvanai](https://github.com/Arwalk/sylvanai) project's `tests/fixtures/logs/` (MIT License, Copyright (c)
2026 Arwalk). Both are real, anonymized WoW: Forever combat logs (build 1.60.1, Advanced Combat Logging on)
used here only as parser/segmenter/summarizer test fixtures; see that project's
`tests/fixtures/logs/README.md` for exactly which lines/encounters each one captures.

- `acl_on_dungeon_boss.txt`: the whole Fenrus the Devourer 5-player dungeon encounter (and two earlier trash
  pulls), with `COMBATANT_INFO` for all five party members.
- `forever_sfk_boss_tail.txt`: the Razorclaw the Butcher encounter, where `ENCOUNTER_END` lands a few ms
  before the boss's killing blow and `UNIT_DIED` -- the fixture this crate's segmenter "END before killing
  blow" test exercises.
