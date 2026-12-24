//! A small on-disk queue for pulls waiting to upload: a crash or restart between a segment closing and its
//! upload succeeding must not lose the pull. Each pending pull is one JSON file in
//! `<data_dir>/pull_queue/<hash>.json`, named by the SHA-256 hex of its canonical JSON body (the same hash
//! [`crate::config::SyncState`] dedupes uploads by).

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use sha2::{Digest as _, Sha256};

use super::types::PullSummary;

pub fn queue_dir() -> Result<PathBuf> {
    let dir = crate::paths::data_dir()?.join("pull_queue");
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    Ok(dir)
}

/// SHA-256 hex of the pull's canonical JSON encoding; stable across re-serialization since it's computed
/// once right after the pull is built and carried alongside it everywhere (queue file name, dedupe key).
pub fn hash_of(body: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(body);
    hex::encode(hasher.finalize())
}

/// Persist a pull waiting to upload. Returns its hash (the queue file's stem).
pub fn enqueue(dir: &Path, summary: &PullSummary) -> Result<String> {
    let json = serde_json::to_vec(summary).context("serializing pull summary")?;
    let hash = hash_of(&json);
    let path = dir.join(format!("{hash}.json"));
    crate::config::atomic_write(&path, &json)?;
    Ok(hash)
}

pub fn remove(dir: &Path, hash: &str) -> Result<()> {
    let path = dir.join(format!("{hash}.json"));
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err).with_context(|| format!("removing {}", path.display())),
    }
}

/// Every pull still waiting in the queue (e.g. left over from a restart), oldest file first.
pub fn load_pending(dir: &Path) -> Vec<(String, PullSummary)> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else { return out };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort_by_key(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok());
    for path in paths {
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else { continue };
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else { continue };
        match serde_json::from_str::<PullSummary>(&text) {
            Ok(summary) => out.push((stem.to_owned(), summary)),
            Err(err) => {
                tracing::warn!("dropping unreadable queued pull {}: {err:#}", path.display());
                let _ = std::fs::remove_file(&path);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> PullSummary {
        serde_json::from_value(serde_json::json!({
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
        .unwrap()
    }

    #[test]
    fn enqueue_then_load_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let summary = sample();
        let hash = enqueue(dir.path(), &summary).unwrap();
        let pending = load_pending(dir.path());
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].0, hash);
        assert_eq!(pending[0].1.encounter.name, "Boss");
        assert!(pending[0].1.damage_hits.is_none(), "pre-feature fixture has no damage_hits");
        assert!(pending[0].1.debuff_windows.is_none(), "pre-feature fixture has no debuff_windows");
        assert_eq!(pending[0].1.pug, None, "pre-feature fixture has no pug field");
        remove(dir.path(), &hash).unwrap();
        assert!(load_pending(dir.path()).is_empty());
    }

    #[test]
    fn pug_pull_round_trips_and_omits_the_field_when_false() {
        let dir = tempfile::tempdir().unwrap();

        let guild = sample();
        let hash = enqueue(dir.path(), &guild).unwrap();
        let on_disk = std::fs::read_to_string(dir.path().join(format!("{hash}.json"))).unwrap();
        assert!(!on_disk.contains("\"pug\""), "guild pull must not serialize an unknown pug field");
        remove(dir.path(), &hash).unwrap();

        let mut pug = sample();
        pug.pug = Some(true);
        let hash = enqueue(dir.path(), &pug).unwrap();
        let on_disk = std::fs::read_to_string(dir.path().join(format!("{hash}.json"))).unwrap();
        assert!(on_disk.contains("\"pug\":true"));
        let pending = load_pending(dir.path());
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].1.pug, Some(true));
    }
}
