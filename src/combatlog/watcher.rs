//! Ties the pieces together: finds every Forever flavor's `Logs` folder, tails its active combat log,
//! parses and segments it into pulls, and uploads each closed pull. Runs as its own tokio task, decoupled
//! from the main engine loop in `sync.rs`; per the engine-UI contract the engine alone owns `Snapshot`, so
//! this module only reports changes over `events_tx` for `sync.rs` to fold in and `publish()`. It still
//! owns the on-disk upload queue and `SyncState` pull-dedupe entries directly (keyed separately from the
//! export hashes `sync.rs` manages, so there's no write conflict).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chrono::Utc;
use flate2::Compression;
use flate2::write::GzEncoder;
use reqwest::Client;
use std::io::Write as _;
use tokio::sync::{mpsc, watch};

use crate::api::{self, ApiError};
use crate::config;
use crate::state::{CombatLogStatus, PullReviewState, PullUpload};
use crate::wow::{discovery, pull_recap};

use super::parser::{self, LineResult};
use super::queue;
use super::segmenter::Segmenter;
use super::tailer::Tailer;
use super::types::{EventKind, PullSummary};

const POLL_INTERVAL: Duration = Duration::from_millis(250);
const ROOT_RESCAN_INTERVAL: Duration = Duration::from_secs(30);
const RETRY_SWEEP_INTERVAL: Duration = Duration::from_secs(60);
const MAX_UPLOAD_ATTEMPTS: u32 = 5;
/// Per the contract: poll `GET /api/pulls/{id}` every 10s for up to 10 minutes until it's reviewed.
const REVIEW_POLL_INTERVAL: Duration = Duration::from_secs(10);
const REVIEW_POLL_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// What the watcher needs from [`crate::state::Settings`] plus the current sync token; sent over a
/// `watch` channel so the engine can push changes without the watcher polling settings itself.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct WatcherConfig {
    pub enabled: bool,
    pub site_url: String,
    pub token: Option<String>,
    pub wow_roots: Vec<PathBuf>,
    pub auto_detect: bool,
    pub notify_on_pull_upload: bool,
    /// Opt-in: tag every pull this watcher closes as a pickup run (`PullSummary.pug`) instead of an
    /// ordinary guild pull. Applied to each log's [`Segmenter`] every poll, so toggling it live only
    /// changes scope for pulls that open afterward (see [`Segmenter::set_pug`]).
    pub pug: bool,
}

/// Reported back to `sync.rs`'s `Engine`, which folds it into `Snapshot` and calls `publish()`.
#[derive(Debug, Clone)]
pub enum WatcherEvent {
    CombatLog(CombatLogStatus),
    PullUploaded(PullUpload),
    /// The review poll for a previously-reported pull learned its attempt number and/or its review's
    /// terminal status (or is still pending after a poll tick).
    PullReviewUpdated {
        id: String,
        attempt: Option<i64>,
        review_status: PullReviewState,
    },
}

struct Watched {
    tailer: Tailer,
    segmenter: Segmenter,
    bad_lines: u64,
    last_advanced: Option<bool>,
}

/// Runs until `config_rx`'s sender is dropped (the engine shutting down). Spawn with `tokio::spawn`.
pub async fn run(
    client: Client,
    mut config_rx: watch::Receiver<WatcherConfig>,
    events_tx: mpsc::UnboundedSender<WatcherEvent>,
) {
    let queue_dir = match queue::queue_dir() {
        Ok(dir) => dir,
        Err(err) => {
            tracing::error!(
                "combat log upload queue unavailable, after-pull review disabled: {err:#}"
            );
            return;
        }
    };

    let mut watched: HashMap<PathBuf, Watched> = HashMap::new();
    let mut last_status = CombatLogStatus::NotFound;
    rescan(&mut watched, &config_rx.borrow());
    let initial_cfg = config_rx.borrow().clone();
    sweep_queue(&client, &initial_cfg, &queue_dir, &events_tx).await;

    let mut poll_interval = tokio::time::interval(POLL_INTERVAL);
    let mut rescan_interval = tokio::time::interval(ROOT_RESCAN_INTERVAL);
    let mut retry_interval = tokio::time::interval(RETRY_SWEEP_INTERVAL);

    loop {
        tokio::select! {
            _ = poll_interval.tick() => {
                let cfg = config_rx.borrow().clone();
                poll_all(&mut watched, &cfg, &client, &queue_dir, &events_tx, &mut last_status).await;
            }
            _ = rescan_interval.tick() => {
                rescan(&mut watched, &config_rx.borrow());
            }
            _ = retry_interval.tick() => {
                let cfg = config_rx.borrow().clone();
                sweep_queue(&client, &cfg, &queue_dir, &events_tx).await;
            }
            changed = config_rx.changed() => {
                if changed.is_err() {
                    break; // sender dropped: the engine is shutting down
                }
                rescan(&mut watched, &config_rx.borrow());
            }
        }
    }
}

/// Every installed flavor's base directory (not its `Logs` subfolder), deduplicated. Used both to find combat
/// logs and as the set of `SideQuest_Inbox` folders a finished pull's recap gets written into.
fn installed_flavor_dirs(cfg: &WatcherConfig) -> Vec<PathBuf> {
    let mut roots = cfg.wow_roots.clone();
    if cfg.auto_detect {
        roots.extend(discovery::detected_roots());
        roots.extend(discovery::default_roots());
    }
    let mut seen = HashSet::new();
    let mut dirs = Vec::new();
    for root in roots {
        for flavor in discovery::find_flavor_dirs(&root) {
            if seen.insert(flavor.clone()) {
                dirs.push(flavor);
            }
        }
    }
    dirs
}

fn discover_logs_dirs(cfg: &WatcherConfig) -> Vec<PathBuf> {
    installed_flavor_dirs(cfg).into_iter().map(|flavor| flavor.join("Logs")).collect()
}

fn rescan(watched: &mut HashMap<PathBuf, Watched>, cfg: &WatcherConfig) {
    let dirs: HashSet<PathBuf> = discover_logs_dirs(cfg).into_iter().collect();
    watched.retain(|dir, _| dirs.contains(dir));
    for dir in dirs {
        watched.entry(dir.clone()).or_insert_with(|| Watched {
            tailer: Tailer::new(dir),
            segmenter: Segmenter::new(env!("CARGO_PKG_VERSION"), ""),
            bad_lines: 0,
            last_advanced: None,
        });
    }
}

async fn poll_all(
    watched: &mut HashMap<PathBuf, Watched>,
    cfg: &WatcherConfig,
    client: &Client,
    queue_dir: &Path,
    events_tx: &mpsc::UnboundedSender<WatcherEvent>,
    last_status: &mut CombatLogStatus,
) {
    let now = Instant::now();
    let mut acl_off_file: Option<String> = None;
    let mut watching_file: Option<String> = None;

    for watched_log in watched.values_mut() {
        watched_log.segmenter.set_pug(cfg.pug);
        match watched_log.tailer.poll() {
            Ok(result) => {
                if let Some(switched) = &result.switched_file {
                    watched_log.segmenter = Segmenter::new(
                        env!("CARGO_PKG_VERSION"),
                        switched.file_name().and_then(|n| n.to_str()).unwrap_or_default(),
                    );
                    watched_log.last_advanced = None;
                }
                if let Some(path) = watched_log.tailer.current_path() {
                    let name =
                        path.file_name().and_then(|n| n.to_str()).unwrap_or_default().to_owned();
                    if watched_log.last_advanced == Some(false) {
                        acl_off_file = Some(name);
                    } else {
                        watching_file = Some(name);
                    }
                }
                for line in result.lines {
                    match parser::parse_line(&line) {
                        LineResult::Event(event) => {
                            if let EventKind::Header { advanced, .. } = &event.kind {
                                watched_log.last_advanced = *advanced;
                            }
                            for pull in watched_log.segmenter.feed(event) {
                                handle_closed_pull(
                                    pull,
                                    cfg,
                                    client.clone(),
                                    queue_dir.to_owned(),
                                    events_tx.clone(),
                                );
                            }
                        }
                        LineResult::Ignored => {}
                        LineResult::Bad => watched_log.bad_lines += 1,
                    }
                }
            }
            Err(err) => tracing::warn!("reading combat log in {}: {err:#}", queue_dir.display()),
        }
        if let Some(pull) = watched_log.segmenter.tick(now) {
            handle_closed_pull(pull, cfg, client.clone(), queue_dir.to_owned(), events_tx.clone());
        }
    }

    let status = match (acl_off_file, watching_file) {
        (Some(log_file), _) => CombatLogStatus::AdvancedLoggingOff { log_file },
        (None, Some(log_file)) => CombatLogStatus::Watching { log_file },
        _ => CombatLogStatus::NotFound,
    };
    if status != *last_status {
        *last_status = status.clone();
        let _ = events_tx.send(WatcherEvent::CombatLog(status));
    }
}

fn handle_closed_pull(
    pull: PullSummary,
    cfg: &WatcherConfig,
    client: Client,
    queue_dir: PathBuf,
    events_tx: mpsc::UnboundedSender<WatcherEvent>,
) {
    if !cfg.enabled {
        return;
    }
    let json = match serde_json::to_vec(&pull) {
        Ok(json) => json,
        Err(err) => {
            tracing::error!("serializing pull summary: {err:#}");
            return;
        }
    };
    let hash = queue::hash_of(&json);
    if config::load_state().is_pull_uploaded(&hash) {
        return; // already uploaded (e.g. the tailer's startup scan-back replayed it)
    }
    if let Err(err) = queue::enqueue(&queue_dir, &pull) {
        tracing::error!("queuing pull for upload: {err:#}");
        return;
    }
    let Some(token) = cfg.token.clone() else {
        return; // nothing to upload with yet; stays queued for the next sweep once signed in
    };
    let gzip_body = match gzip(&json) {
        Ok(body) => body,
        Err(err) => {
            tracing::error!("gzipping pull summary: {err:#}");
            return;
        }
    };
    tokio::spawn(attempt_upload(UploadAttempt {
        client,
        site_url: cfg.site_url.clone(),
        token,
        hash,
        gzip_body,
        queue_dir,
        events_tx,
        notify: cfg.notify_on_pull_upload,
        success: pull.encounter.success,
        encounter_name: pull.encounter.name,
        boss_hp_pct_end: pull.boss_hp_pct_end,
        flavor_dirs: installed_flavor_dirs(cfg),
    }));
}

async fn sweep_queue(
    client: &Client,
    cfg: &WatcherConfig,
    queue_dir: &Path,
    events_tx: &mpsc::UnboundedSender<WatcherEvent>,
) {
    if !cfg.enabled {
        return;
    }
    let Some(token) = cfg.token.clone() else { return };
    let sync_state = config::load_state();
    for (hash, summary) in queue::load_pending(queue_dir) {
        if sync_state.is_pull_uploaded(&hash) {
            let _ = queue::remove(queue_dir, &hash);
            continue;
        }
        let json = match serde_json::to_vec(&summary) {
            Ok(json) => json,
            Err(_) => continue,
        };
        let Ok(gzip_body) = gzip(&json) else { continue };
        tokio::spawn(attempt_upload(UploadAttempt {
            client: client.clone(),
            site_url: cfg.site_url.clone(),
            token: token.clone(),
            hash,
            gzip_body,
            queue_dir: queue_dir.to_owned(),
            events_tx: events_tx.clone(),
            notify: cfg.notify_on_pull_upload,
            success: summary.encounter.success,
            encounter_name: summary.encounter.name,
            boss_hp_pct_end: summary.boss_hp_pct_end,
            flavor_dirs: installed_flavor_dirs(cfg),
        }));
    }
}

struct UploadAttempt {
    client: Client,
    site_url: String,
    token: String,
    hash: String,
    gzip_body: Vec<u8>,
    queue_dir: PathBuf,
    events_tx: mpsc::UnboundedSender<WatcherEvent>,
    notify: bool,
    success: bool,
    encounter_name: String,
    boss_hp_pct_end: Option<f64>,
    /// Every installed flavor's base dir, so the recap can be written to each once the review finishes.
    flavor_dirs: Vec<PathBuf>,
}

/// Tries the upload with capped exponential backoff on network/5xx errors; gives up (leaving the pull
/// queued for the next periodic sweep) on anything else, since retrying a 400/401/403/404 won't help.
async fn attempt_upload(req: UploadAttempt) {
    let mut backoff = Duration::from_secs(2);
    for attempt in 0..MAX_UPLOAD_ATTEMPTS {
        match api::upload_pull(&req.client, &req.site_url, &req.token, req.gzip_body.clone()).await
        {
            Ok(resp) => {
                let _ = queue::remove(&req.queue_dir, &req.hash);
                let mut sync_state = config::load_state();
                sync_state.mark_pull_uploaded(&req.hash, Utc::now());
                if let Err(err) = config::save_state(&sync_state) {
                    tracing::warn!("saving pull dedupe state: {err:#}");
                }
                let pull_upload = PullUpload {
                    id: resp.id.clone(),
                    success: req.success,
                    encounter_name: req.encounter_name.clone(),
                    boss_hp_pct_end: req.boss_hp_pct_end.map(|p| (p * 10.0).round() as i32),
                    attempt: None,
                    uploaded_at: Utc::now(),
                    url: resp.url,
                    review_status: PullReviewState::Pending,
                };
                let _ = req.events_tx.send(WatcherEvent::PullUploaded(pull_upload));
                if req.notify {
                    let label = if req.success { "Kill" } else { "Wipe" };
                    crate::notifications::notify(
                        "SideQuest Companion",
                        &format!("{label} · {} — pull uploaded", req.encounter_name),
                    );
                }
                spawn_review_poll(
                    req.client.clone(),
                    req.site_url.clone(),
                    resp.id,
                    req.flavor_dirs.clone(),
                    req.events_tx.clone(),
                );
                return;
            }
            Err(ApiError::Network(_, _) | ApiError::Timeout(_) | ApiError::Server(_, _))
                if attempt + 1 < MAX_UPLOAD_ATTEMPTS =>
            {
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_secs(60));
            }
            Err(err @ ApiError::BadRequest(_)) => {
                // The site will never take this summary: drop it rather than retry it every minute forever.
                tracing::warn!("the site rejected a pull review, dropping it: {err:#}");
                let _ = queue::remove(&req.queue_dir, &req.hash);
                return;
            }
            Err(err) => {
                tracing::warn!("uploading pull review failed: {err:#}");
                return;
            }
        }
    }
}

pub(super) fn gzip(data: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(data)?;
    encoder.finish()
}

/// Per the contract: poll the pull until its review finishes, then write `PullRecap.lua` into every
/// installed flavor's `SideQuest_Inbox` folder. Runs independently of `attempt_upload`'s retry loop -- once
/// the upload succeeds (new or duplicate), the id is permanent regardless of what happens next.
fn spawn_review_poll(
    client: Client,
    site_url: String,
    id: String,
    flavor_dirs: Vec<PathBuf>,
    events_tx: mpsc::UnboundedSender<WatcherEvent>,
) {
    tokio::spawn(async move {
        let detail = match api::poll_pull_until_reviewed(
            &client,
            &site_url,
            &id,
            REVIEW_POLL_INTERVAL,
            REVIEW_POLL_TIMEOUT,
        )
        .await
        {
            Ok(detail) => detail,
            Err(err) => {
                tracing::warn!("polling pull {id}'s review: {err:#}");
                return;
            }
        };

        let review_status = match detail.review_status {
            api::PullReviewStatus::Pending => {
                tracing::warn!(
                    "pull {id}'s review is still pending after {:?}; not writing a recap",
                    REVIEW_POLL_TIMEOUT
                );
                let _ = events_tx.send(WatcherEvent::PullReviewUpdated {
                    id,
                    attempt: Some(detail.attempt),
                    review_status: PullReviewState::Pending,
                });
                return;
            }
            api::PullReviewStatus::Done => PullReviewState::Done,
            api::PullReviewStatus::Failed => PullReviewState::Failed,
            api::PullReviewStatus::Skipped => PullReviewState::Skipped,
        };
        let _ = events_tx.send(WatcherEvent::PullReviewUpdated {
            id: id.clone(),
            attempt: Some(detail.attempt),
            review_status,
        });

        let recap = build_recap(&detail);
        for flavor_dir in &flavor_dirs {
            if let Err(err) = pull_recap::write(flavor_dir, &recap) {
                tracing::warn!("writing pull recap into {}: {err:#}", flavor_dir.display());
            }
        }
    });
}

/// Builds the in-game recap from a finished `PullDetail`: `review.analysis.callouts` when there's an
/// analysis, else one death-only line per `summary.deaths` so the addon still has something.
fn build_recap(detail: &api::PullDetail) -> pull_recap::PullRecap {
    let lines = match detail.review.as_ref().and_then(|r| r.analysis.as_ref()) {
        Some(analysis) => analysis
            .callouts
            .iter()
            .map(|c| pull_recap::RecapLine {
                kind: c.kind.clone(),
                name: c.name.clone(),
                text: c.text.clone(),
            })
            .collect(),
        None => detail
            .summary
            .deaths
            .iter()
            .map(|death| {
                let name = detail
                    .summary
                    .units
                    .get(death.unit)
                    .map(|u| u.name.clone())
                    .unwrap_or_else(|| "Someone".to_owned());
                let spell = death
                    .killing_blow
                    .as_ref()
                    .map(|kb| kb.spell.clone())
                    .unwrap_or_else(|| "something".to_owned());
                let text = format!("{name} died to {spell} at {}", format_mmss(death.t));
                pull_recap::RecapLine { kind: "death".to_owned(), name, text }
            })
            .collect(),
    };
    let mut last_casts = std::collections::BTreeMap::new();
    // The addon knows which ranks share a cooldown. Keep just the latest
    // successful use of each rank, not the entire rotation.
    for cast in detail.summary.player_casts.as_deref().unwrap_or_default() {
        let Some(unit) = detail.summary.units.get(cast.unit) else {
            continue;
        };
        if unit.guid.is_empty() || cast.t > detail.fight_ms.max(0) as u64 {
            continue;
        }
        let at = (detail.started_at.timestamp_millis() + cast.t as i64) / 1000;
        last_casts
            .entry(cast.unit)
            .or_insert_with(|| (unit.guid.clone(), std::collections::BTreeMap::new()))
            .1
            .insert(cast.spell_id, at);
    }
    pull_recap::PullRecap {
        last_casts: last_casts.into_values().collect(),
        id: detail.id.clone(),
        url: detail.url.clone(),
        encounter: detail.encounter_name.clone(),
        attempt: detail.attempt,
        success: detail.success,
        boss_hp_pct: if detail.success { None } else { detail.boss_hp_pct_end },
        fight_s: detail.fight_ms / 1000,
        started_at: detail.started_at,
        headline: detail.review.as_ref().and_then(|r| r.headline.clone()),
        lines,
    }
}

/// Formats milliseconds from `ENCOUNTER_START` as `m:ss`, e.g. `4:26`.
fn format_mmss(ms: i64) -> String {
    let total_secs = ms.max(0) / 1000;
    format!("{}:{:02}", total_secs / 60, total_secs % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pull_recap_keeps_latest_cast_by_guid_at_server_time() {
        let detail: api::PullDetail = serde_json::from_value(serde_json::json!({
            "id": "example", "url": "https://example.org/", "encounter_name": "Ala'ro",
            "started_at": "2026-12-22T08:06:08.324Z", "attempt": 7, "fight_ms": 368709,
            "success": false, "review_status": "skipped",
            "summary": {
                "units": [{"name": "Oak", "guid": "Player-1"}, {"name": "Oak", "guid": "Player-2"}],
                "player_casts": [
                    {"t": 1200, "unit": 1, "spell_id": 29166, "spell": "Innervate"},
                    {"t": 149581, "unit": 0, "spell_id": 20748, "spell": "Rebirth"},
                    {"t": 367888, "unit": 1, "spell_id": 29166, "spell": "Innervate"}
                ]
            }
        }))
        .unwrap();
        let recap = build_recap(&detail);
        let dir = tempfile::tempdir().unwrap();
        pull_recap::write(dir.path(), &recap).unwrap();
        let lua = std::fs::read_to_string(
            dir.path().join("Interface/AddOns/SideQuest_Inbox/PullRecap.lua"),
        )
        .unwrap();
        assert!(lua.contains(r#"["Player-1"] = { [20748] = 1797926917, }"#));
        assert!(lua.contains(r#"["Player-2"] = { [29166] = 1797927136, }"#));
    }
}
